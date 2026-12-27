//! The statements of a transaction on the store's one table.

use super::worker::prep;
use super::*;
use postgres::types::ToSql;
use std::ops::Bound;

/// The `AND k …` conditions for a range, numbering parameters from `next`; the keys in
/// their order.
fn bounds_sql(lo: &Bound<Vec<u8>>, hi: &Bound<Vec<u8>>, mut next: usize) -> (String, Vec<Vec<u8>>) {
    let mut sql = String::new();
    let mut keys = Vec::new();
    for (b, incl, excl) in [(lo, ">=", ">"), (hi, "<=", "<")] {
        let (op, k) = match b {
            Bound::Included(k) => (incl, k),
            Bound::Excluded(k) => (excl, k),
            Bound::Unbounded => continue,
        };
        sql.push_str(&format!(" AND k {op} ${next}"));
        next += 1;
        keys.push(k.clone());
    }
    (sql, keys)
}

/// A transaction's connection, as the store's [`crate::Read`] and [`crate::Write`] use it.
pub(crate) struct Session {
    conn: Conn,
    /// The store's table as its statements name it, the schema with it: the connection may
    /// serve other stores too.
    kv: String,
}

type RawRow = (Vec<u8>, Vec<u8>);

impl Session {
    /// A session on `conn`, which is the store's for now.
    pub(super) fn new(conn: Conn) -> Session {
        let kv = format!("{}.kv", quote_ident(&conn.cfg.schema));
        Session { conn, kv }
    }

    pub(crate) fn get(&self, tbl: &'static str, k: Vec<u8>) -> io::Result<Option<Vec<u8>>> {
        let sql = format!("SELECT v FROM {} WHERE tbl = $1 AND k = $2", self.kv);
        self.conn.call(move |w| {
            w.run(|c, st| {
                let s = prep(c, st, &sql)?;
                c.query_opt(&s, &[&tbl, &k])?
                    .map(|r| r.try_get::<_, Vec<u8>>(0))
                    .transpose()
            })
        })
    }

    pub(crate) fn page(
        &self,
        tbl: &'static str,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
        rev: bool,
        limit: usize,
    ) -> io::Result<Vec<RawRow>> {
        let kv = self.kv.clone();
        self.conn.call(move |w| {
            w.run(|c, st| {
                let (cond, keys) = bounds_sql(&lo, &hi, 2);
                let order = if rev { "DESC" } else { "ASC" };
                let sql = format!(
                    "SELECT k, v FROM {kv} WHERE tbl = $1{cond} ORDER BY k {order} LIMIT ${}",
                    2 + keys.len()
                );
                let s = prep(c, st, &sql)?;
                let limit = i64::try_from(limit).unwrap_or(i64::MAX);
                let mut p: Vec<&(dyn ToSql + Sync)> = vec![&tbl];
                for k in &keys {
                    p.push(k);
                }
                p.push(&limit);
                c.query(&s, &p)?
                    .iter()
                    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
                    .collect()
            })
        })
    }

    pub(crate) fn count(
        &self,
        tbl: &'static str,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
    ) -> io::Result<u64> {
        let kv = self.kv.clone();
        self.conn.call(move |w| {
            w.run(|c, st| {
                let (cond, keys) = bounds_sql(&lo, &hi, 2);
                let s = prep(
                    c,
                    st,
                    &format!("SELECT count(*) FROM {kv} WHERE tbl = $1{cond}"),
                )?;
                let mut p: Vec<&(dyn ToSql + Sync)> = vec![&tbl];
                for k in &keys {
                    p.push(k);
                }
                let n: i64 = c.query_one(&s, &p)?.try_get(0)?;
                Ok(n.max(0) as u64)
            })
        })
    }

    pub(crate) fn tables(&self) -> io::Result<Vec<String>> {
        // The distinct names by skipping through the index: one probe per table, not a scan of
        // every row.
        let sql = format!(
            "WITH RECURSIVE t AS ( \
               (SELECT tbl FROM {kv} ORDER BY tbl LIMIT 1) \
               UNION ALL \
               SELECT (SELECT r.tbl FROM {kv} r WHERE r.tbl > t.tbl ORDER BY r.tbl LIMIT 1) \
               FROM t WHERE t.tbl IS NOT NULL) \
             SELECT tbl FROM t WHERE tbl IS NOT NULL",
            kv = self.kv
        );
        self.conn.call(move |w| {
            w.run(|c, st| {
                let s = prep(c, st, &sql)?;
                c.query(&s, &[])?.iter().map(|r| r.try_get(0)).collect()
            })
        })
    }

    pub(crate) fn insert(&self, tbl: &'static str, k: Vec<u8>, v: Vec<u8>) -> io::Result<()> {
        let sql = format!(
            "INSERT INTO {} (tbl, k, v) VALUES ($1, $2, $3) \
             ON CONFLICT (tbl, k) DO UPDATE SET v = EXCLUDED.v",
            self.kv
        );
        self.conn.call(move |w| {
            w.run(|c, st| {
                let s = prep(c, st, &sql)?;
                c.execute(&s, &[&tbl, &k, &v])?;
                Ok(())
            })
        })
    }

    pub(crate) fn remove(&self, tbl: &'static str, k: Vec<u8>) -> io::Result<Option<Vec<u8>>> {
        let sql = format!(
            "DELETE FROM {} WHERE tbl = $1 AND k = $2 RETURNING v",
            self.kv
        );
        self.conn.call(move |w| {
            w.run(|c, st| {
                let s = prep(c, st, &sql)?;
                c.query_opt(&s, &[&tbl, &k])?
                    .map(|r| r.try_get::<_, Vec<u8>>(0))
                    .transpose()
            })
        })
    }

    pub(crate) fn pop(&self, tbl: &'static str, last: bool) -> io::Result<Option<RawRow>> {
        let order = if last { "DESC" } else { "ASC" };
        let sql = format!(
            "DELETE FROM {kv} WHERE tbl = $1 AND k = \
             (SELECT k FROM {kv} WHERE tbl = $1 ORDER BY k {order} LIMIT 1) \
             RETURNING k, v",
            kv = self.kv
        );
        self.conn.call(move |w| {
            w.run(|c, st| {
                let s = prep(c, st, &sql)?;
                c.query_opt(&s, &[&tbl])?
                    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
                    .transpose()
            })
        })
    }

    pub(crate) fn remove_range(
        &self,
        tbl: &'static str,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
    ) -> io::Result<u64> {
        let kv = self.kv.clone();
        self.conn.call(move |w| {
            w.run(|c, st| {
                let (cond, keys) = bounds_sql(&lo, &hi, 2);
                let s = prep(c, st, &format!("DELETE FROM {kv} WHERE tbl = $1{cond}"))?;
                let mut p: Vec<&(dyn ToSql + Sync)> = vec![&tbl];
                for k in &keys {
                    p.push(k);
                }
                c.execute(&s, &p)
            })
        })
    }

    pub(crate) fn remove_keys(&self, tbl: &'static str, keys: Vec<Vec<u8>>) -> io::Result<u64> {
        let sql = format!("DELETE FROM {} WHERE tbl = $1 AND k = ANY($2)", self.kv);
        self.conn.call(move |w| {
            w.run(|c, st| {
                let s = prep(c, st, &sql)?;
                c.execute(&s, &[&tbl, &keys])
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_conditions() {
        let (sql, keys) = bounds_sql(&Bound::Included(vec![1]), &Bound::Excluded(vec![9]), 2);
        assert_eq!(sql, " AND k >= $2 AND k < $3");
        assert_eq!(keys, vec![vec![1], vec![9]]);
        let (sql, keys) = bounds_sql(&Bound::Unbounded, &Bound::Included(vec![9]), 2);
        assert_eq!(sql, " AND k <= $2");
        assert_eq!(keys.len(), 1);
        let (sql, _) = bounds_sql(&Bound::Unbounded, &Bound::Unbounded, 2);
        assert!(sql.is_empty());
    }
}
