//! Handsets, and the people the site's program signed in (§V.13).

use super::*;
use crate::model::{Handset, Person};

impl Store {
    // ---- handsets (§V.13)

    pub fn handsets(&self) -> io::Result<Vec<Handset>> {
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(HANDSETS, .., false, |_, v| {
                if let Ok(h) = serde_json::from_slice::<Handset>(&v) {
                    out.push(h);
                }
                Ok(true)
            })
        })?;
        Ok(out)
    }

    pub fn put_handset(&self, h: &Handset) -> io::Result<()> {
        self.put_handsets([h])
    }

    /// These records in one write: all of them kept, or none.
    pub fn put_handsets<'a>(&self, list: impl IntoIterator<Item = &'a Handset>) -> io::Result<()> {
        self.kv.write(|w| {
            for h in list {
                let v = serde_json::to_vec(h).map_err(db_err)?;
                self.record_ok()?;
                w.insert(HANDSETS, h.id.as_str(), v.as_slice())?;
            }
            Ok(())
        })
    }

    pub fn remove_handset(&self, id: &str) -> io::Result<()> {
        self.kv.write(|w| {
            self.record_ok()?;
            w.remove(HANDSETS, id).map(|_| ())
        })
    }

    /// Whether a record's write may go on: always, but in this crate's tests
    /// (`fail_record`).
    fn record_ok(&self) -> io::Result<()> {
        #[cfg(test)]
        {
            let left = &self.fail_record;
            let was = left.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
            if was == Ok(1) {
                return Err(db_err("the disk is full"));
            }
        }
        Ok(())
    }

    // ---- people the site's program signed in (§V.13)

    pub fn people(&self) -> io::Result<Vec<Person>> {
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(PEOPLE, .., false, |_, v| {
                if let Ok(p) = serde_json::from_slice::<Person>(&v) {
                    out.push(p);
                }
                Ok(true)
            })
        })?;
        Ok(out)
    }

    pub fn put_person(&self, p: &Person) -> io::Result<()> {
        let v = serde_json::to_vec(p).map_err(db_err)?;
        self.kv.write(|w| {
            self.record_ok()?;
            w.insert(PEOPLE, p.assigned.id.as_str(), v.as_slice())
        })
    }

    pub fn remove_person(&self, id: &str) -> io::Result<()> {
        self.kv.write(|w| {
            self.record_ok()?;
            w.remove(PEOPLE, id).map(|_| ())
        })
    }
}
