//! The same for Swift and Kotlin, where JSON is text.
use crate::{Client, DeviceKind, Error, Following, Incoming, Kept, Seen, Vault, http};
use http_body_util::BodyExt;
use std::{collections::HashMap, path::PathBuf, sync::Arc};

#[uniffi::remote(Enum)]
pub enum DeviceKind {
    Ios,
    Android,
    Desktop,
    Web,
    Cli,
    Companion,
    Worker,
}

/// What a follower gets to see, in order. An `event` is JSON.
#[derive(uniffi::Enum)]
pub enum SeiSeen {
    /// It is in the history for good. If its text was shown live in `block`, it takes its place.
    Event {
        event: String,
        block: Option<String>,
        cursor: Option<String>,
    },
    /// Live text, at the end of what `block` shows or in place of it.
    Text {
        block: String,
        text: String,
        replace: bool,
    },
    /// Part of the history was purged here.
    Purged,
    /// What follows happens now.
    CaughtUp,
    /// Forget everything shown so far: the history comes anew.
    Reset,
    /// The Session does nothing more for now.
    Settled {
        status: String,
        cursor: Option<String>,
    },
}

fn json(text: &str) -> Result<serde_json::Value, Error> {
    serde_json::from_str(text).map_err(|e| Error::Local {
        why: format!("this is not JSON: {e}"),
    })
}

/// A key for one change. The same change asked for again with it is made once.
#[uniffi::export]
fn new_key() -> String {
    crate::new_key()
}

/// A key that notices for this phone are sealed for, and nothing else.
#[derive(uniffi::Record)]
pub struct SeiPushKey {
    /// It stays on the phone, for the part of the application that shows notices.
    pub private_key: String,
    /// It goes to the Space as `push_key`.
    pub public_key: String,
}

fn local(e: sei_client_core::Error) -> Error {
    Error::Local { why: e.to_string() }
}

#[uniffi::export]
fn new_push_key() -> Result<SeiPushKey, Error> {
    let made = crate::push::new_key().map_err(local)?;
    Ok(SeiPushKey {
        private_key: made.private,
        public_key: made.public,
    })
}

/// The JSON in a notice, if it is for this phone and from the Space with `space_key`.
#[uniffi::export]
fn open_notice(
    private_key: String,
    space_key: String,
    registration: String,
    sealed: String,
) -> Result<String, Error> {
    crate::push::open(&private_key, &space_key, &registration, &sealed).map_err(local)
}

/// Answer the invitation `link`, and remember the Space in `dir` as `name`.
#[uniffi::export(async_runtime = "tokio")]
async fn pair(
    dir: String,
    link: String,
    name: String,
    label: String,
    kind: DeviceKind,
) -> Result<(), Error> {
    crate::pair(&PathBuf::from(dir), &link, &name, &label, kind).await
}

/// Take over the new address of a Space that is remembered in `dir`, from a link that its Owner made
/// with `sei space link`. Gives the name it has there. It stays paired as it was.
#[uniffi::export]
fn find_again(dir: String, link: String) -> Result<String, Error> {
    crate::find_again(&PathBuf::from(dir), &link)
}

/// Say that this phone changed networks or woke up. Call it whenever the system tells you so:
/// nothing else notices, and the connections would go on where they were.
#[uniffi::export(async_runtime = "tokio")]
async fn network_change() {
    crate::network_change().await;
}

/// The names of the Spaces that are remembered in `dir`.
#[uniffi::export]
fn paired(dir: String) -> Result<Vec<String>, Error> {
    crate::paired(&PathBuf::from(dir))
}

/// The Spaces that are remembered in `dir`, and which each says it is. None of them is asked.
#[uniffi::export]
fn spaces(dir: String) -> Result<Vec<crate::Paired>, Error> {
    crate::spaces(&PathBuf::from(dir))
}

/// A device that a Space was to revoke, and that it did not say it has.
#[derive(uniffi::Record)]
pub struct SeiRevoking {
    /// What the Space is called here, or `local` for the one on this machine.
    pub space: String,
    pub device_id: String,
    pub label: String,
    /// Why the Space said no. Else it is not known whether it heard of this.
    pub refused: Option<String>,
}

fn all(revoking: Vec<crate::Revoking>) -> Vec<SeiRevoking> {
    let all = revoking.into_iter().map(|one| SeiRevoking {
        space: one.space,
        device_id: one.device_id,
        label: one.label,
        refused: one.refused,
    });
    all.collect()
}

/// The devices that Spaces were asked to revoke, and did not say they have.
#[uniffi::export]
fn revoking(dir: String) -> Result<Vec<SeiRevoking>, Error> {
    crate::revoking(&PathBuf::from(dir)).map(all)
}

/// Forget a Space in `dir`, and what it was still to revoke. The Space goes on knowing this device until that is revoked there.
#[uniffi::export]
fn forget(dir: String, name: String) -> Result<(), Error> {
    crate::forget(&PathBuf::from(dir), &name)
}

/// Where the application keeps secrets, such as the keychain. The text holds the keys of this
/// device, and is to be kept as it is.
#[uniffi::export(with_foreign)]
pub trait SeiVault: Send + Sync {
    fn load(&self) -> Result<Option<String>, Error>;
    /// In place of what was there. It must be safe when this returns.
    fn save(&self, text: String) -> Result<(), Error>;
}

/// What the application threw that it did not declare.
impl From<uniffi::UnexpectedUniFFICallbackError> for Error {
    fn from(e: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Local { why: e.reason }
    }
}

struct Foreign(Arc<dyn SeiVault>);

impl Vault for Foreign {
    fn load(&self) -> std::io::Result<Option<String>> {
        self.0.load().map_err(std::io::Error::other)
    }

    fn save(&self, text: &str) -> std::io::Result<()> {
        self.0.save(text.to_owned()).map_err(std::io::Error::other)
    }
}

/// The Spaces of an application that keeps them itself, in place of a folder. Only one of these
/// at a time may use the same vault.
#[derive(uniffi::Object)]
pub struct SeiKept(Kept);

#[uniffi::export(async_runtime = "tokio")]
impl SeiKept {
    #[uniffi::constructor]
    pub fn new(vault: Arc<dyn SeiVault>) -> Self {
        Self(Kept::new(Foreign(vault)))
    }

    /// Answer the invitation `link`, and remember the Space as `name`.
    pub async fn pair(
        &self,
        link: String,
        name: String,
        label: String,
        kind: DeviceKind,
    ) -> Result<(), Error> {
        self.0.pair(&link, &name, &label, kind).await
    }

    /// Take over a new address of a Space, from a link made with `sei space link`.
    pub fn find_again(&self, link: String) -> Result<String, Error> {
        self.0.find_again(&link)
    }

    pub fn paired(&self) -> Result<Vec<String>, Error> {
        self.0.paired()
    }

    pub fn spaces(&self) -> Result<Vec<crate::Paired>, Error> {
        self.0.spaces()
    }

    pub fn revoking(&self) -> Result<Vec<SeiRevoking>, Error> {
        self.0.revoking().map(all)
    }

    /// The Space goes on knowing this device until that is revoked there.
    pub fn forget(&self, name: String) -> Result<(), Error> {
        self.0.forget(&name)
    }

    pub fn client(&self, space: String) -> Arc<SeiClient> {
        Arc::new(SeiClient(self.0.client(&space)))
    }
}

/// One Space.
#[derive(uniffi::Object)]
pub struct SeiClient(Client);

#[uniffi::export(async_runtime = "tokio")]
impl SeiClient {
    /// The Space called `space` in `dir`, or else the one that `dir` holds on this machine.
    #[uniffi::constructor]
    pub fn new(dir: String, space: Option<String>) -> Self {
        Self(Client::new(dir, space.as_deref()))
    }

    /// Ask for something. `params` and the answer are JSON. Give a change a key.
    pub async fn call(
        &self,
        method: String,
        params: String,
        key: Option<String>,
    ) -> Result<String, Error> {
        let answer = self.0.call(&method, json(&params)?, key).await?;
        Ok(answer.to_string())
    }

    /// Have the Space revoke a device, and say whether it did. Until it did, `revoking` has it.
    pub async fn revoke(&self, device_id: String, label: String) -> Result<crate::Revoked, Error> {
        self.0.revoke(&device_id, &label).await
    }

    /// Do not ask for that any more. The device may still get in.
    pub fn give_up(&self, device_id: String) -> Result<(), Error> {
        self.0.give_up(&device_id)
    }

    /// Look for the Space at the official relay too, once, and remember where it is. Only for when
    /// the user asks to try again.
    pub async fn retry(&self) -> Result<(), Error> {
        self.0.retry().await
    }

    /// Send one HTTP request to the Space, such as `POST /ag-ui`. It is sent once.
    pub async fn http(
        &self,
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    ) -> Result<Arc<SeiAnswer>, Error> {
        let mut request = http::Request::builder().method(&*method).uri(path);
        for (name, value) in &headers {
            request = request.header(name, value);
        }
        let request = request.body(body.into()).map_err(|e| Error::Local {
            why: format!("this is no HTTP request: {e}"),
        })?;
        let (head, body) = self.0.http(request).await?.into_parts();
        let body = tokio::sync::Mutex::new(body);
        Ok(Arc::new(SeiAnswer { head, body }))
    }

    /// Have the page that a service of a workspace shows at `port` of the Space's machine at a
    /// port of this one. Every application on this device can open it until this is let go.
    pub async fn preview(&self, workspace: String, port: u16) -> Result<Arc<SeiPreview>, Error> {
        Ok(Arc::new(SeiPreview(
            self.0.preview(&workspace, port).await?,
        )))
    }

    /// See what a Session did and does, until it has nothing more to do.
    pub async fn follow(&self, session: String, cursor: Option<String>) -> Arc<SeiFollowing> {
        Arc::new(SeiFollowing(self.0.follow(&session, cursor)))
    }
}

/// A page of the Space's machine at `http://127.0.0.1:<port>`, for as long as this is there.
#[derive(uniffi::Object)]
pub struct SeiPreview(crate::Preview);

#[uniffi::export]
impl SeiPreview {
    pub fn port(&self) -> u16 {
        self.0.port()
    }
}

/// An answer in HTTP, whose body comes in pieces. Letting go of it ends the connection.
#[derive(uniffi::Object)]
pub struct SeiAnswer {
    head: http::response::Parts,
    body: tokio::sync::Mutex<Incoming>,
}

#[uniffi::export(async_runtime = "tokio")]
impl SeiAnswer {
    pub fn status(&self) -> u16 {
        self.head.status.as_u16()
    }

    pub fn header(&self, name: String) -> Option<String> {
        let value = self.head.headers.get(name)?;
        value.to_str().ok().map(str::to_owned)
    }

    /// The next piece, or nothing at the end. An error means that the answer was cut off.
    pub async fn next(&self) -> Result<Option<Vec<u8>>, Error> {
        let mut body = self.body.lock().await;
        while let Some(piece) = body.frame().await {
            let piece = piece.map_err(|e| Error::Unreachable { why: e.to_string() })?;
            if let Ok(data) = piece.into_data() {
                return Ok(Some(data.into()));
            }
        }
        Ok(None)
    }
}

/// A Session that is followed, also while the connection comes and goes.
#[derive(uniffi::Object)]
pub struct SeiFollowing(Following);

#[uniffi::export(async_runtime = "tokio")]
impl SeiFollowing {
    /// What comes next, or nothing once there is nothing more to follow.
    pub async fn next(&self) -> Result<Option<SeiSeen>, Error> {
        Ok(self.0.next().await?.map(|(seen, cursor)| match seen {
            Seen::Event { event, block } => SeiSeen::Event {
                event: event.to_string(),
                block,
                cursor,
            },
            Seen::Text {
                block,
                text,
                replace,
            } => SeiSeen::Text {
                block,
                text,
                replace,
            },
            Seen::Purged => SeiSeen::Purged,
            Seen::CaughtUp => SeiSeen::CaughtUp,
            Seen::Reset => SeiSeen::Reset,
            Seen::Settled { status } => SeiSeen::Settled { status, cursor },
        }))
    }
}
