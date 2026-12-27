//! Channels, the site's settings and its users', and a user who was removed.

use super::transmissions::change;
use super::*;
use crate::model::{Channel, Settings, UserSettings};

/// What a removed site user's name becomes where it was who someone is, so whoever has the
/// name next isn't them.
fn former(name: &str) -> String {
    format!("{FORMER_PREFIX}{name}")
}

/// What the key of a site user who was removed starts with ([`Store::forget_user`]).
pub const FORMER_PREFIX: &str = "former:";

impl Store {
    // ---- channels

    pub fn channels(&self) -> io::Result<Vec<Channel>> {
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(CHANNELS, .., false, |_, v| {
                if let Ok(c) = serde_json::from_slice::<Channel>(&v) {
                    out.push(c);
                }
                Ok(true)
            })
        })?;
        out.sort_by_key(|c| c.name.to_lowercase());
        Ok(out)
    }

    /// Stores a channel; `id` 0 gives it a new number. Returns it as stored.
    pub fn put_channel(&self, mut c: Channel) -> io::Result<Channel> {
        self.kv.write(|w| {
            if c.id == 0 {
                let n = meta_u64(w.get(META, "next_channel")?).max(1);
                c.id = n as u32;
                w.insert(META, "next_channel", (n + 1).to_le_bytes().as_slice())?;
            }
            w.insert(
                CHANNELS,
                &c.id,
                serde_json::to_vec(&c).map_err(db_err)?.as_slice(),
            )
        })?;
        Ok(c)
    }

    pub fn remove_channel(&self, id: u32) -> io::Result<bool> {
        self.kv.write(|w| Ok(w.remove(CHANNELS, &id)?.is_some()))
    }

    // ---- settings

    /// The site's settings: the defaults when none were ever saved; `Err` when they can't
    /// be read (`InvalidData`: the record is damaged).
    pub fn settings(&self) -> io::Result<Settings> {
        match self.kv.read(|r| r.get(META, "settings"))? {
            None => Ok(Settings::default()),
            Some(v) => serde_json::from_slice(&v).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("the settings' record is damaged: {e}"),
                )
            }),
        }
    }

    /// Keeps the settings' record as it is now beside it (`settings_damaged`), before a
    /// save takes its place: one that can't be read may be mended by hand.
    pub fn keep_damaged_settings(&self) -> io::Result<()> {
        self.kv.write(|w| match w.get(META, "settings")? {
            Some(v) => w.insert(META, "settings_damaged", v.as_slice()),
            None => Ok(()),
        })
    }

    pub fn put_settings(&self, s: &Settings) -> io::Result<()> {
        let v = serde_json::to_vec(s).map_err(db_err)?;
        self.kv.write(|w| w.insert(META, "settings", v.as_slice()))
    }

    /// A person's settings, for showing or following them: the defaults when they can't be
    /// read. Never to be written back changed ([`try_user_settings`](Self::try_user_settings)).
    pub fn user_settings(&self, name: &str) -> UserSettings {
        self.try_user_settings(name).unwrap_or_default()
    }

    /// A person's settings: the defaults when none were ever saved; `Err` when they can't be
    /// read (`InvalidData`: the record is damaged).
    pub fn try_user_settings(&self, name: &str) -> io::Result<UserSettings> {
        match self.kv.read(|r| r.get(USERS, name))? {
            None => Ok(UserSettings::default()),
            Some(v) => serde_json::from_slice(&v).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("a person's settings are damaged: {e}"),
                )
            }),
        }
    }

    /// `name`'s settings made unreadable, as when the store fails.
    #[cfg(test)]
    pub(crate) fn damage_user_settings(&self, name: &str) {
        self.kv
            .write(|w| w.insert(USERS, name, b"{".as_slice()))
            .unwrap();
    }

    pub fn put_user_settings(&self, name: &str, s: &UserSettings) -> io::Result<()> {
        let v = serde_json::to_vec(s).map_err(db_err)?;
        self.kv.write(|w| w.insert(USERS, name, v.as_slice()))
    }

    /// Site user `name` was removed: their direct messages and settings go, and what was
    /// said to, by or with them is a former user's ([`FORMER_PREFIX`]; the name shown
    /// stays). (Whoever was given the name next had all of it.) In small writes, as the
    /// clean-up's.
    pub fn forget_user(&self, name: &str) -> io::Result<()> {
        self.flush()?;
        let mut mine: Vec<Vec<u8>> = Vec::new();
        let mut said: Vec<Vec<u8>> = Vec::new();
        let mut talks: Vec<u64> = Vec::new();
        let is = |k: Option<&str>| k == Some(name);
        self.kv.read(|r| {
            r.scan(MESSAGES, .., false, |k, v| {
                if let Ok(m) = serde_json::from_slice::<Message>(&v) {
                    let pair = m.conv.strip_prefix("d:").and_then(|p| p.split_once('\n'));
                    if pair.is_some_and(|(a, b)| a == name || b == name) {
                        mine.push(k);
                    } else if is(m.conversation.as_deref()) {
                        said.push(k);
                    }
                }
                Ok(true)
            })?;
            r.scan(TRANSMISSIONS, .., false, |k, v| {
                if serde_json::from_slice::<Transmission>(&v).is_ok_and(|t| {
                    t.from_key() == name
                        || is(t.conversation.as_deref())
                        || t.to.iter().any(|x| x == name)
                }) {
                    talks.push(k);
                }
                Ok(true)
            })
        })?;
        for batch in mine.chunks(PRUNE_BATCH) {
            self.kv.write(|w| {
                for k in batch {
                    w.remove(MESSAGES, k.as_slice())?;
                }
                Ok(())
            })?;
        }
        for batch in said.chunks(PRUNE_BATCH) {
            self.kv.write(|w| {
                for k in batch {
                    let Some(mut m) = w
                        .get(MESSAGES, k.as_slice())?
                        .and_then(|v| serde_json::from_slice::<Message>(&v).ok())
                    else {
                        continue;
                    };
                    m.conversation = Some(former(name));
                    let v = serde_json::to_vec(&m).map_err(db_err)?;
                    w.insert(MESSAGES, k.as_slice(), v.as_slice())?;
                }
                Ok(())
            })?;
        }
        for batch in talks.chunks(PRUNE_BATCH) {
            self.kv.write(|w| {
                for id in batch {
                    change(w, *id, |t| {
                        if t.from_key() == name {
                            t.from_id = Some(former(name));
                        }
                        if t.conversation.as_deref() == Some(name) {
                            t.conversation = Some(former(name));
                        }
                        for x in t.to.iter_mut().filter(|x| x.as_str() == name) {
                            *x = former(name);
                        }
                    })?;
                }
                Ok(())
            })?;
        }
        self.kv.write(|w| w.remove(USERS, name).map(|_| ()))
    }
}
