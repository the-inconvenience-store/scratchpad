# Scratchpad contributor guidance

## Glossary

- **Block**: One independently styled, editable, syntax-aware section in the
  Scratchpad. Use `Block` in domain types, functions, fields, actions, settings,
  tests, persistence schema, and user-facing copy.
- **Scratchpad**: The ordered collection of blocks presented as one continuous
  editor.
- **Note**: Generic prose only when it does not refer to a Scratchpad block, such
  as third-party syntax metadata or example text. Do not use “note” as a synonym
  for the app's `Block` concept.
- **Legacy note identifier**: An old persisted filename, table name, or
  keybinding key retained only inside a compatibility migration. Keep these
  identifiers isolated from current APIs and user-facing copy.

New features and refactors must preserve this terminology distinction.
