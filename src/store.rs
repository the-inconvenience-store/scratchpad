use std::{fs, path::PathBuf, time::Duration};

use directories::ProjectDirs;
use rusqlite::{Connection, Transaction, params};
use thiserror::Error;

use crate::model::Note;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("could not determine the application data directory")]
    MissingDataDirectory,
    #[error("could not create the application data directory")]
    CreateDataDirectory(#[source] std::io::Error),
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
        Self::open(project_dirs.data_dir().join("notes.sqlite3"))
    }

    pub fn open(path: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let store = Self { path: path.into() };
        let connection = store.connect()?;
        connection.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS notes (
                id          INTEGER PRIMARY KEY,
                position    INTEGER NOT NULL,
                body        TEXT NOT NULL,
                syntax      TEXT NOT NULL DEFAULT 'text',
                syntax_manually_selected INTEGER NOT NULL DEFAULT 0,
                updated_at  INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE UNIQUE INDEX IF NOT EXISTS notes_position ON notes(position);
            ",
        )?;
        migrate_note_language_columns(&connection)?;
        Ok(store)
    }

    pub fn load(&self) -> Result<Vec<Note>, StoreError> {
        let connection = self.connect()?;
        let mut statement =
            connection.prepare(
                "SELECT id, body, syntax, syntax_manually_selected
                 FROM notes ORDER BY position ASC",
            )?;
        let rows = statement.query_map([], |row| {
            Ok(Note {
                id: Some(row.get(0)?),
                body: row.get(1)?,
                syntax: row.get(2)?,
                syntax_manually_selected: row.get(3)?,
            })
        })?;
        let notes = rows.collect::<Result<Vec<_>, _>>()?;

        if notes.is_empty() {
            Ok(vec![Note {
                id: None,
                body: String::new(),
                syntax: "text".to_owned(),
                syntax_manually_selected: false,
            }])
        } else {
            Ok(notes)
        }
    }

    pub fn save(&self, notes: &[Note]) -> Result<Vec<Note>, StoreError> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction()?;
        transaction.execute("DELETE FROM notes", [])?;

        let saved = notes
            .iter()
            .enumerate()
            .map(|(position, note)| save_note(&transaction, position, note))
            .collect::<Result<Vec<_>, _>>()?;

        transaction.commit()?;
        Ok(saved)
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

fn migrate_note_language_columns(connection: &Connection) -> Result<(), rusqlite::Error> {
    let mut statement = connection.prepare("PRAGMA table_info(notes)")?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;

    if !columns.iter().any(|column| column == "syntax") {
        connection.execute(
            "ALTER TABLE notes ADD COLUMN syntax TEXT NOT NULL DEFAULT 'text'",
            [],
        )?;
    }
    if !columns
        .iter()
        .any(|column| column == "syntax_manually_selected")
    {
        connection.execute(
            "ALTER TABLE notes ADD COLUMN syntax_manually_selected INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    Ok(())
}

fn save_note(
    transaction: &Transaction<'_>,
    position: usize,
    note: &Note,
) -> Result<Note, rusqlite::Error> {
    transaction.execute(
        "INSERT INTO notes
            (position, body, syntax, syntax_manually_selected, updated_at)
         VALUES (?1, ?2, ?3, ?4, unixepoch())",
        params![
            position as i64,
            note.body,
            note.syntax,
            note.syntax_manually_selected
        ],
    )?;

    Ok(Note {
        id: Some(transaction.last_insert_rowid()),
        body: note.body.clone(),
        syntax: note.syntax.clone(),
        syntax_manually_selected: note.syntax_manually_selected,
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
    fn load_should_return_one_empty_note_for_new_database() {
        let store = temporary_store();

        assert_eq!(
            store
                .load()
                .unwrap_or_else(|error| panic!("load failed: {error}")),
            vec![Note {
                id: None,
                body: String::new(),
                syntax: "text".to_owned(),
                syntax_manually_selected: false,
            }]
        );
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn save_should_replace_notes_in_display_order() {
        let store = temporary_store();
        let notes = vec![
            Note {
                id: None,
                body: "second".to_owned(),
                syntax: "rust".to_owned(),
                syntax_manually_selected: true,
            },
            Note {
                id: None,
                body: "first".to_owned(),
                syntax: "markdown".to_owned(),
                syntax_manually_selected: false,
            },
        ];
        store
            .save(&notes)
            .unwrap_or_else(|error| panic!("save failed: {error}"));

        assert_eq!(
            store
                .load()
                .unwrap_or_else(|error| panic!("load failed: {error}"))
                .into_iter()
                .map(|note| note.body)
                .collect::<Vec<_>>(),
            vec!["second", "first"]
        );
        let _ = fs::remove_file(store.path());
    }
}
