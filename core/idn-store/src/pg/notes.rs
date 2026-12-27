//! The rows of the `meta` table: the notes, the store's own values and the restore mark; and
//! the schema dropped.

use super::*;

/// The `meta` rows that are notes ([`Pg::notes`]): this, then the note's own key.
const NOTE: &str = "note.";

impl Pg {
    /// The notes whose keys start with `prefix` (each key without [`NOTE`]), in the
    /// order of their keys.
    pub(crate) fn notes(&self, prefix: &str) -> io::Result<Vec<(String, String)>> {
        let p = format!("{NOTE}{prefix}");
        let rows = self.ask_own(move |c| {
            c.query(
                "SELECT key, value FROM meta WHERE starts_with(key, $1) ORDER BY key",
                &[&p],
            )?
            .iter()
            .map(|r| Ok((r.try_get::<_, String>(0)?, r.try_get::<_, String>(1)?)))
            .collect::<Result<Vec<(String, String)>, postgres::Error>>()
        })?;
        Ok(rows
            .into_iter()
            .filter_map(|(k, v)| Some((k.strip_prefix(NOTE)?.to_owned(), v)))
            .collect())
    }

    /// Sets the note `key` to `value`.
    pub(crate) fn set_note(&self, key: &str, value: &str) -> io::Result<()> {
        let (key, value) = (format!("{NOTE}{key}"), value.to_owned());
        self.on_own(0, move |c| {
            c.execute(
                "INSERT INTO meta (key, value) VALUES ($1, $2) \
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&key, &value],
            )
            .map(drop)
        })
    }

    /// Takes the note `key` away if it is still `value`; whether it was.
    pub(crate) fn take_note(&self, key: &str, value: &str) -> io::Result<bool> {
        let (key, value) = (format!("{NOTE}{key}"), value.to_owned());
        self.on_own(0, move |c| {
            c.execute(
                "DELETE FROM meta WHERE key = $1 AND value = $2",
                &[&key, &value],
            )
            .map(|n| n > 0)
        })
    }

    pub(crate) fn meta_get(&self, key: &str) -> io::Result<Option<String>> {
        let key = key.to_owned();
        self.ask_writer(move |c| {
            Ok(
                c.query_opt("SELECT value FROM meta WHERE key = $1", &[&key])?
                    .map(|r| r.get::<_, String>(0)),
            )
        })
    }

    pub(crate) fn meta_set(&self, key: &str, value: &str) -> io::Result<()> {
        let (key, value) = (key.to_owned(), value.to_owned());
        self.on_writer(move |c| {
            c.execute(
                "INSERT INTO meta (key, value) VALUES ($1, $2) \
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[&key, &value],
            )
            .map(drop)
        })
    }

    pub(crate) fn restored(&self) -> io::Result<bool> {
        self.ask_writer(|c| {
            Ok(
                c.query_opt("SELECT 1 FROM meta WHERE key = 'restored'", &[])?
                    .is_some(),
            )
        })
    }

    /// Sets the restore mark (kept as it is when already set).
    pub(crate) fn mark_restored(&self) -> io::Result<()> {
        self.on_writer(|c| {
            c.execute(
                "INSERT INTO meta (key, value) VALUES ('restored', '1') \
                 ON CONFLICT (key) DO NOTHING",
                &[],
            )
            .map(drop)
        })
    }

    pub(crate) fn clear_restored(&self) -> io::Result<()> {
        self.on_writer(|c| {
            c.execute("DELETE FROM meta WHERE key = 'restored'", &[])
                .map(drop)
        })
    }

    /// Drops the schema with everything in it.
    pub(crate) fn drop_schema(&self) -> io::Result<()> {
        let schema = quote_ident(&self.cfg.schema);
        self.on_writer(move |c| c.batch_execute(&format!("DROP SCHEMA {schema} CASCADE")))
    }
}
