use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use directories::ProjectDirs;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use thiserror::Error;

use crate::model::Block;

const DATABASE_FILENAME: &str = "blocks.sqlite3";
const LEGACY_DATABASE_FILENAME: &str = "notes.sqlite3";

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("could not determine the application data directory")]
    MissingDataDirectory,
    #[error("could not create the application data directory")]
    CreateDataDirectory(#[source] std::io::Error),
    #[error("could not migrate the legacy Scratchpad database")]
    MigrateLegacyDatabase(#[source] std::io::Error),
    #[error("SQLite operation failed")]
    Sqlite(#[from] rusqlite::Error),
}

#[derive(Clone, Debug)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn open_default() -> Result<Self, StoreError> {
        let project_dirs = ProjectDirs::from("dev", "Scratchpad", "Scratchpad")
            .ok_or(StoreError::MissingDataDirectory)?;
        fs::create_dir_all(project_dirs.data_dir()).map_err(StoreError::CreateDataDirectory)?;
        let path = migrate_legacy_database_file(project_dirs.data_dir())?;
        Self::open(path)
    }

    pub fn open(path: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let store = Self { path: path.into() };
        let connection = store.connect()?;
        migrate_legacy_block_table(&connection)?;
        connection.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS blocks (
                id          INTEGER PRIMARY KEY,
                position    INTEGER NOT NULL,
                body        TEXT NOT NULL,
                syntax      TEXT NOT NULL DEFAULT 'text',
                syntax_manually_selected INTEGER NOT NULL DEFAULT 0,
                updated_at  INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE UNIQUE INDEX IF NOT EXISTS blocks_position ON blocks(position);
            CREATE TABLE IF NOT EXISTS keybindings (
                action      TEXT PRIMARY KEY,
                keystroke   TEXT NOT NULL,
                updated_at  INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE TABLE IF NOT EXISTS preferences (
                key         TEXT PRIMARY KEY,
                value       TEXT NOT NULL,
                updated_at  INTEGER NOT NULL DEFAULT (unixepoch())
            );
            ",
        )?;
        migrate_block_language_columns(&connection)?;
        migrate_legacy_keybinding_ids(&connection)?;
        Ok(store)
    }

    pub fn load(&self) -> Result<Vec<Block>, StoreError> {
        let connection = self.connect()?;
        let mut statement = connection.prepare(
            "SELECT id, body, syntax, syntax_manually_selected
                 FROM blocks ORDER BY position ASC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(Block {
                id: Some(row.get(0)?),
                body: row.get(1)?,
                syntax: row.get(2)?,
                syntax_manually_selected: row.get(3)?,
            })
        })?;
        let blocks = rows.collect::<Result<Vec<_>, _>>()?;

        if blocks.is_empty() {
            Ok(vec![Block {
                id: None,
                body: String::new(),
                syntax: "text".to_owned(),
                syntax_manually_selected: false,
            }])
        } else {
            Ok(blocks)
        }
    }

    pub fn save(&self, blocks: &[Block]) -> Result<Vec<Block>, StoreError> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction()?;
        transaction.execute("DELETE FROM blocks", [])?;

        let saved = blocks
            .iter()
            .enumerate()
            .map(|(position, block)| save_block(&transaction, position, block))
            .collect::<Result<Vec<_>, _>>()?;

        transaction.commit()?;
        Ok(saved)
    }

    pub fn load_keybindings(&self) -> Result<BTreeMap<String, String>, StoreError> {
        let connection = self.connect()?;
        let mut statement =
            connection.prepare("SELECT action, keystroke FROM keybindings ORDER BY action")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn set_keybinding(&self, action: &str, keystroke: Option<&str>) -> Result<(), StoreError> {
        let connection = self.connect()?;
        if let Some(keystroke) = keystroke {
            connection.execute(
                "INSERT INTO keybindings (action, keystroke, updated_at)
                 VALUES (?1, ?2, unixepoch())
                 ON CONFLICT(action) DO UPDATE SET
                    keystroke = excluded.keystroke,
                    updated_at = unixepoch()",
                params![action, keystroke],
            )?;
        } else {
            connection.execute("DELETE FROM keybindings WHERE action = ?1", [action])?;
        }
        Ok(())
    }

    pub fn load_preferences(&self) -> Result<BTreeMap<String, String>, StoreError> {
        let connection = self.connect()?;
        let mut statement =
            connection.prepare("SELECT key, value FROM preferences ORDER BY key")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn set_preference(&self, key: &str, value: Option<&str>) -> Result<(), StoreError> {
        let connection = self.connect()?;
        if let Some(value) = value {
            connection.execute(
                "INSERT INTO preferences (key, value, updated_at)
                 VALUES (?1, ?2, unixepoch())
                 ON CONFLICT(key) DO UPDATE SET
                    value = excluded.value,
                    updated_at = unixepoch()",
                params![key, value],
            )?;
        } else {
            connection.execute("DELETE FROM preferences WHERE key = ?1", [key])?;
        }
        Ok(())
    }

    fn connect(&self) -> Result<Connection, StoreError> {
        let connection = Connection::open(&self.path)?;
        connection.busy_timeout(Duration::from_secs(2))?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        connection.pragma_update(None, "wal_autocheckpoint", 100)?;
        Ok(connection)
    }

    #[cfg(test)]
    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

fn migrate_legacy_database_file(data_dir: &Path) -> Result<PathBuf, StoreError> {
    let path = data_dir.join(DATABASE_FILENAME);
    let legacy_path = data_dir.join(LEGACY_DATABASE_FILENAME);

    if !path.exists() && legacy_path.exists() {
        let connection = Connection::open(&legacy_path)?;
        connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        drop(connection);
        fs::rename(legacy_path, &path).map_err(StoreError::MigrateLegacyDatabase)?;
    }

    Ok(path)
}

fn migrate_legacy_block_table(connection: &Connection) -> Result<(), rusqlite::Error> {
    if !table_exists(connection, "blocks")? && table_exists(connection, "notes")? {
        connection.execute_batch(
            "
            ALTER TABLE notes RENAME TO blocks;
            DROP INDEX IF EXISTS notes_position;
            ",
        )?;
    }
    Ok(())
}

fn table_exists(connection: &Connection, table: &str) -> Result<bool, rusqlite::Error> {
    connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |_| Ok(true),
        )
        .optional()
        .map(|exists| exists.unwrap_or(false))
}

fn migrate_block_language_columns(connection: &Connection) -> Result<(), rusqlite::Error> {
    let mut statement = connection.prepare("PRAGMA table_info(blocks)")?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;

    if !columns.iter().any(|column| column == "syntax") {
        connection.execute(
            "ALTER TABLE blocks ADD COLUMN syntax TEXT NOT NULL DEFAULT 'text'",
            [],
        )?;
    }
    if !columns
        .iter()
        .any(|column| column == "syntax_manually_selected")
    {
        connection.execute(
            "ALTER TABLE blocks ADD COLUMN syntax_manually_selected INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    Ok(())
}

fn migrate_legacy_keybinding_ids(connection: &Connection) -> Result<(), rusqlite::Error> {
    for (legacy_id, block_id) in [
        ("create_block", "create_block_after"),
        ("create_note", "create_block_after"),
        ("move_to_note_start", "move_to_block_start"),
        ("move_to_note_end", "move_to_block_end"),
    ] {
        connection.execute(
            "INSERT OR IGNORE INTO keybindings (action, keystroke, updated_at)
             SELECT ?2, keystroke, updated_at FROM keybindings WHERE action = ?1",
            params![legacy_id, block_id],
        )?;
        connection.execute("DELETE FROM keybindings WHERE action = ?1", [legacy_id])?;
    }
    Ok(())
}

fn save_block(
    transaction: &Transaction<'_>,
    position: usize,
    block: &Block,
) -> Result<Block, rusqlite::Error> {
    transaction.execute(
        "INSERT INTO blocks
            (position, body, syntax, syntax_manually_selected, updated_at)
         VALUES (?1, ?2, ?3, ?4, unixepoch())",
        params![
            position as i64,
            block.body,
            block.syntax,
            block.syntax_manually_selected
        ],
    )?;

    Ok(Block {
        id: Some(transaction.last_insert_rowid()),
        body: block.body.clone(),
        syntax: block.syntax.clone(),
        syntax_manually_selected: block.syntax_manually_selected,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary_store() -> Store {
        let path = std::env::temp_dir().join(format!(
            "scratchpad-store-{}-{}.sqlite3",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = fs::remove_file(&path);
        Store::open(path).unwrap_or_else(|error| panic!("temporary store should open: {error}"))
    }

    #[test]
    fn load_should_return_one_empty_block_for_new_database() {
        let store = temporary_store();

        assert_eq!(
            store
                .load()
                .unwrap_or_else(|error| panic!("load failed: {error}")),
            vec![Block {
                id: None,
                body: String::new(),
                syntax: "text".to_owned(),
                syntax_manually_selected: false,
            }]
        );
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn save_should_replace_blocks_in_display_order() {
        let store = temporary_store();
        let blocks = vec![
            Block {
                id: None,
                body: "second".to_owned(),
                syntax: "rust".to_owned(),
                syntax_manually_selected: true,
            },
            Block {
                id: None,
                body: "first".to_owned(),
                syntax: "markdown".to_owned(),
                syntax_manually_selected: false,
            },
        ];
        store
            .save(&blocks)
            .unwrap_or_else(|error| panic!("save failed: {error}"));

        assert_eq!(
            store
                .load()
                .unwrap_or_else(|error| panic!("load failed: {error}"))
                .into_iter()
                .map(|block| (block.body, block.syntax, block.syntax_manually_selected))
                .collect::<Vec<_>>(),
            vec![
                ("second".to_owned(), "rust".to_owned(), true),
                ("first".to_owned(), "markdown".to_owned(), false),
            ]
        );
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn open_should_migrate_existing_blocks_without_losing_content() {
        let path = std::env::temp_dir().join(format!(
            "scratchpad-migration-{}-{}.sqlite3",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = fs::remove_file(&path);
        let connection = Connection::open(&path)
            .unwrap_or_else(|error| panic!("legacy database should open: {error}"));
        connection
            .execute_batch(
                "
                CREATE TABLE blocks (
                    id INTEGER PRIMARY KEY,
                    position INTEGER NOT NULL,
                    body TEXT NOT NULL,
                    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
                );
                INSERT INTO blocks (position, body) VALUES (0, '# Existing block');
                ",
            )
            .unwrap_or_else(|error| panic!("legacy database setup failed: {error}"));
        drop(connection);

        let store =
            Store::open(&path).unwrap_or_else(|error| panic!("migration should succeed: {error}"));
        let blocks = store
            .load()
            .unwrap_or_else(|error| panic!("migrated blocks should load: {error}"));

        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].body, "# Existing block");
        assert_eq!(blocks[0].syntax, "text");
        assert!(!blocks[0].syntax_manually_selected);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn open_should_migrate_legacy_block_table_and_keybinding_ids() {
        let path = std::env::temp_dir().join(format!(
            "scratchpad-legacy-migration-{}-{}.sqlite3",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = fs::remove_file(&path);
        let connection = Connection::open(&path)
            .unwrap_or_else(|error| panic!("legacy database should open: {error}"));
        connection
            .execute_batch(
                "
                CREATE TABLE notes (
                    id INTEGER PRIMARY KEY,
                    position INTEGER NOT NULL,
                    body TEXT NOT NULL,
                    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
                );
                INSERT INTO notes (position, body) VALUES (0, '# Existing block');
                CREATE TABLE keybindings (
                    action TEXT PRIMARY KEY,
                    keystroke TEXT NOT NULL,
                    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
                );
                INSERT INTO keybindings (action, keystroke)
                    VALUES
                        ('create_note', 'secondary-shift-enter'),
                        ('create_block', 'secondary-alt-n');
                ",
            )
            .unwrap_or_else(|error| panic!("legacy database setup failed: {error}"));
        drop(connection);

        let store =
            Store::open(&path).unwrap_or_else(|error| panic!("migration should succeed: {error}"));
        let blocks = store
            .load()
            .unwrap_or_else(|error| panic!("migrated blocks should load: {error}"));
        let keybindings = store
            .load_keybindings()
            .unwrap_or_else(|error| panic!("migrated keybindings should load: {error}"));

        assert_eq!(blocks[0].body, "# Existing block");
        assert_eq!(
            keybindings.get("create_block_after"),
            Some(&"secondary-alt-n".to_owned())
        );
        assert!(!keybindings.contains_key("create_block"));
        assert!(!keybindings.contains_key("create_note"));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn legacy_database_file_should_be_renamed() {
        let data_dir = std::env::temp_dir().join(format!(
            "scratchpad-file-migration-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = fs::remove_dir_all(&data_dir);
        fs::create_dir_all(&data_dir)
            .unwrap_or_else(|error| panic!("temporary directory should be created: {error}"));
        let legacy_path = data_dir.join(LEGACY_DATABASE_FILENAME);
        let connection = Connection::open(&legacy_path)
            .unwrap_or_else(|error| panic!("legacy database should be created: {error}"));
        connection
            .execute_batch("CREATE TABLE legacy (value TEXT)")
            .unwrap_or_else(|error| panic!("legacy database should be initialized: {error}"));
        drop(connection);

        let migrated_path = migrate_legacy_database_file(&data_dir)
            .unwrap_or_else(|error| panic!("file migration should succeed: {error}"));

        assert_eq!(migrated_path, data_dir.join(DATABASE_FILENAME));
        assert!(migrated_path.exists());
        assert!(!legacy_path.exists());
        let _ = fs::remove_dir_all(data_dir);
    }

    #[test]
    fn keybinding_should_persist() {
        let store = temporary_store();
        store
            .set_keybinding("open_settings", Some("cmd-alt-,"))
            .unwrap_or_else(|error| panic!("keybinding should save: {error}"));

        let saved = store
            .load_keybindings()
            .unwrap_or_else(|error| panic!("keybindings should load: {error}"));
        assert_eq!(saved.get("open_settings"), Some(&"cmd-alt-,".to_owned()));
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn keybinding_reset_should_remove_override() {
        let store = temporary_store();
        store
            .set_keybinding("open_settings", Some("cmd-alt-,"))
            .unwrap_or_else(|error| panic!("keybinding should save: {error}"));

        store
            .set_keybinding("open_settings", None)
            .unwrap_or_else(|error| panic!("keybinding should reset: {error}"));
        let reset = store
            .load_keybindings()
            .unwrap_or_else(|error| panic!("reset keybindings should load: {error}"));
        assert!(!reset.contains_key("open_settings"));
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn preference_should_persist() {
        let store = temporary_store();
        store
            .set_preference("editor.tab_width", Some("8"))
            .unwrap_or_else(|error| panic!("preference should save: {error}"));

        let preferences = store
            .load_preferences()
            .unwrap_or_else(|error| panic!("preferences should load: {error}"));
        assert_eq!(preferences.get("editor.tab_width"), Some(&"8".to_owned()));
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn preference_reset_should_remove_override() {
        let store = temporary_store();
        store
            .set_preference("editor.tab_width", Some("8"))
            .unwrap_or_else(|error| panic!("preference should save: {error}"));

        store
            .set_preference("editor.tab_width", None)
            .unwrap_or_else(|error| panic!("preference should reset: {error}"));
        let preferences = store
            .load_preferences()
            .unwrap_or_else(|error| panic!("preferences should load: {error}"));
        assert!(!preferences.contains_key("editor.tab_width"));
        let _ = fs::remove_file(store.path());
    }
}
