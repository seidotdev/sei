//! Who may send to which phone. A phone's token is known by nothing but a random name outside of
//! here, is only used once somebody proved to get what is sent to it, and is erased as soon as
//! that is over.
use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sei_crypto::{PublicKey, SIGNATURE_LEN, verify};
use sei_types::push::{PURPOSE, Provider, signed};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    sync::Mutex,
};

/// Seconds to confirm a registration.
pub const CONFIRM: i64 = 5 * 60;
const TRIES: i64 = 5;
/// How far the clock of a Space may be off, in seconds. For as long as this, what is over is
/// remembered by its key, so that the same request does not begin it again.
const CLOCK: i64 = 10 * 60;
/// One that nobody used for this long is over.
const UNUSED: i64 = 180 * 24 * 60 * 60;
/// So many may wait to be confirmed at once.
const WAITING: i64 = 10_000;

/// Why a request does not count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum No {
    /// There is no such registration, or it is over. The Space has to forget it.
    Gone,
    Unauthorized,
    /// It was sent before.
    Replayed,
    /// Its time is over.
    Expired,
    /// It is not what was sent to the phone.
    Wrong,
    /// The phone has not confirmed it, or has already.
    State,
    Full,
    Broken,
}

impl From<rusqlite::Error> for No {
    fn from(e: rusqlite::Error) -> Self {
        // It names no values.
        eprintln!(
            "sei-push: its state cannot be used: {}",
            e.sqlite_error_code()
                .map_or_else(|| "unknown".into(), |code| format!("{code:?}"))
        );
        Self::Broken
    }
}

/// Where a notice goes.
pub struct Route {
    pub provider: Provider,
    pub token: String,
}

/// A request as it came, and what it is signed with.
pub struct Signed<'a> {
    pub path: &'a str,
    pub body: &'a [u8],
    pub signature: &'a [u8; SIGNATURE_LEN],
}

impl Signed<'_> {
    fn by(&self, key: &PublicKey) -> bool {
        verify(key, PURPOSE, &signed(self.path, self.body), self.signature)
    }
}

pub struct Grants(Mutex<Connection>);

struct Row {
    provider: Provider,
    token: Option<String>,
    challenge: Option<String>,
    tries: i64,
}

/// Bytes nobody can guess, as a name.
pub fn secret() -> Result<String, No> {
    let bytes = sei_crypto::random::<32>().map_err(|_| No::Broken)?;
    Ok(BASE64URL_NOPAD.encode(&bytes))
}

fn hash(text: &str) -> String {
    HEXLOWER.encode(&Sha256::digest(text))
}

impl Grants {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(path)?;
        // It has everybody's tokens.
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        let made = (|| {
            let db = Connection::open(path)?;
            db.busy_timeout(std::time::Duration::from_secs(5))?;
            db.execute_batch(
                "PRAGMA journal_mode=TRUNCATE; PRAGMA synchronous=FULL; PRAGMA secure_delete=ON;
                 PRAGMA temp_store=MEMORY;
                 CREATE TABLE IF NOT EXISTS grants(
                   id TEXT PRIMARY KEY,
                   sender BLOB NOT NULL UNIQUE,
                   provider TEXT NOT NULL CHECK (provider IN ('apns','fcm')),
                   token TEXT,                      -- NULL once it is over
                   seq INTEGER NOT NULL DEFAULT 0,
                   challenge TEXT,                  -- its hash; NULL once it is confirmed
                   tries INTEGER NOT NULL DEFAULT 0,
                   until INTEGER NOT NULL,          -- to be confirmed
                   used_at INTEGER NOT NULL
                 ) STRICT;
                 CREATE INDEX IF NOT EXISTS waiting ON grants(until) WHERE challenge IS NOT NULL;",
            )?;
            Ok::<_, rusqlite::Error>(db)
        })();
        made.map(|db| Self(Mutex::new(db)))
            .map_err(io::Error::other)
    }

    fn change<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T, No>) -> Result<T, No> {
        let mut db = self.0.lock().unwrap();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let done = f(&tx);
        // Also when the answer is no: what was tried counts.
        tx.commit()?;
        done
    }

    /// Whether a request to begin is one that this key signed just now.
    pub fn fresh(request: &Signed<'_>, sender: &PublicKey, at: i64, now: i64) -> Result<(), No> {
        if !request.by(sender) {
            return Err(No::Unauthorized);
        }
        match (at / 1000).abs_diff(now) <= CLOCK as u64 {
            true => Ok(()),
            false => Err(No::Expired),
        }
    }

    /// Its name, and what has to come back from the phone.
    pub fn begin(&self, sender: &PublicKey, to: &Route, now: i64) -> Result<(String, String), No> {
        let (id, challenge) = (secret()?, secret()?);
        self.change(|tx| {
            clean(tx, now)?;
            let known = tx
                .prepare_cached("SELECT 1 FROM grants WHERE sender=?")?
                .exists([sender])?;
            if known {
                return Err(No::Replayed);
            }
            let waiting: i64 = tx.query_row(
                "SELECT count(*) FROM grants WHERE challenge IS NOT NULL",
                [],
                |r| r.get(0),
            )?;
            if waiting >= WAITING {
                return Err(No::Full);
            }
            tx.execute(
                "INSERT INTO grants(id,sender,provider,token,challenge,until,used_at) VALUES(?,?,?,?,?,?,?)",
                params![id, sender, to.provider.name(), to.token, hash(&challenge), now + CONFIRM, now],
            )?;
            Ok(())
        })?;
        Ok((id, challenge))
    }

    /// Take a request that is signed and that did not come before.
    fn take(
        tx: &Transaction<'_>,
        request: &Signed<'_>,
        id: &str,
        seq: i64,
        now: i64,
    ) -> Result<Row, No> {
        clean(tx, now)?;
        let found = tx
            .query_row(
                "SELECT sender,seq,provider,token,challenge,tries FROM grants WHERE id=?",
                [id],
                |r| {
                    let row = Row {
                        provider: match r.get_ref(2)?.as_str()? {
                            "apns" => Provider::Apns,
                            _ => Provider::Fcm,
                        },
                        token: r.get(3)?,
                        challenge: r.get(4)?,
                        tries: r.get(5)?,
                    };
                    Ok((r.get::<_, PublicKey>(0)?, r.get::<_, i64>(1)?, row))
                },
            )
            .optional()?;
        let (sender, last, row) = found.ok_or(No::Gone)?;
        if !request.by(&sender) {
            return Err(No::Unauthorized);
        }
        if row.token.is_none() {
            return Err(No::Gone);
        }
        if seq <= last {
            return Err(No::Replayed);
        }
        tx.execute(
            "UPDATE grants SET seq=?,used_at=? WHERE id=?",
            params![seq, now, id],
        )?;
        Ok(row)
    }

    pub fn confirm(
        &self,
        request: &Signed<'_>,
        id: &str,
        seq: i64,
        challenge: &str,
        now: i64,
    ) -> Result<(), No> {
        self.change(|tx| {
            let row = Self::take(tx, request, id, seq, now)?;
            let sent = row.challenge.ok_or(No::State)?;
            // Both are hashes, so how long this takes says nothing about what was sent.
            if hash(challenge) == sent {
                tx.execute("UPDATE grants SET challenge=NULL WHERE id=?", [id])?;
                return Ok(());
            }
            if row.tries + 1 >= TRIES {
                over(tx, id, now)?;
                return Err(No::Gone);
            }
            tx.execute("UPDATE grants SET tries=tries+1 WHERE id=?", [id])?;
            Err(No::Wrong)
        })
    }

    /// Where to send a notice, if that may be.
    pub fn route(&self, request: &Signed<'_>, id: &str, seq: i64, now: i64) -> Result<Route, No> {
        self.change(|tx| {
            let row = Self::take(tx, request, id, seq, now)?;
            match (row.challenge, row.token) {
                (None, Some(token)) => Ok(Route {
                    provider: row.provider,
                    token,
                }),
                _ => Err(No::State),
            }
        })
    }

    pub fn revoke(&self, request: &Signed<'_>, id: &str, seq: i64, now: i64) -> Result<(), No> {
        self.change(|tx| {
            Self::take(tx, request, id, seq, now)?;
            over(tx, id, now)
        })
    }

    /// The provider does not know the phone any more, or never did.
    pub fn end(&self, id: &str, now: i64) -> Result<(), No> {
        self.change(|tx| over(tx, id, now))
    }
}

fn over(tx: &Transaction<'_>, id: &str, now: i64) -> Result<(), No> {
    tx.execute(
        "UPDATE grants SET token=NULL,challenge=NULL,used_at=? WHERE id=?",
        params![now, id],
    )?;
    Ok(())
}

fn clean(tx: &Transaction<'_>, now: i64) -> Result<(), No> {
    tx.prepare_cached(
        "UPDATE grants SET token=NULL,challenge=NULL,used_at=?1 WHERE challenge IS NOT NULL AND until<=?1",
    )?
    .execute([now])?;
    // Twice, since the clock of the Space may be behind or ahead.
    tx.prepare_cached("DELETE FROM grants WHERE used_at<?1 OR (token IS NULL AND used_at<?2)")?
        .execute([now - UNUSED, now - 2 * CLOCK])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sei_crypto::Signer;

    #[test]
    fn what_is_not_confirmed_or_not_used_ends_by_itself() {
        let dir = tempfile::tempdir().unwrap();
        let grants = Grants::open(&dir.path().join("state.db")).unwrap();
        let key = Signer::generate().unwrap();
        let signature = key.sign(PURPOSE, &signed("/", b""));
        let request = Signed {
            path: "/",
            body: b"",
            signature: &signature,
        };
        let to = || Route {
            provider: Provider::Fcm,
            token: "t".into(),
        };
        let begin = |now| grants.begin(&key.public(), &to(), now);
        let (id, challenge) = begin(0).unwrap();
        let late = grants.confirm(&request, &id, 1, &challenge, CONFIRM);
        assert_eq!(late, Err(No::Gone));
        // The same request counts as one that came before for as long as it could count at all.
        assert_eq!(begin(CONFIRM + 2 * CLOCK).err(), Some(No::Replayed));
        let (id, challenge) = begin(CONFIRM + 2 * CLOCK + 1).unwrap();
        let now = CONFIRM + 2 * CLOCK + 2;
        grants.confirm(&request, &id, 1, &challenge, now).unwrap();
        assert!(grants.route(&request, &id, 2, now + UNUSED).is_ok());
        let unused = grants.route(&request, &id, 3, now + 2 * UNUSED + 1);
        assert_eq!(unused.err(), Some(No::Gone));

        let fresh = |at: i64, now| Grants::fresh(&request, &key.public(), at * 1000, now);
        assert_eq!(fresh(1000, 1000 + CLOCK), Ok(()));
        assert_eq!(fresh(1000 + CLOCK + 1, 1000), Err(No::Expired));
        let other = Signer::generate().unwrap().public();
        assert_eq!(Grants::fresh(&request, &other, 0, 0), Err(No::Unauthorized));
    }
}
