//! One request with a credential, and its answer without it.
use crate::{Egress, Refused, Secret};
use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, combinators::BoxBody};
use hyper::{
    Request, Response,
    body::{Frame, Incoming},
    header::{self, HeaderMap, HeaderName, HeaderValue},
};
use std::{
    pin::Pin,
    task::{Context, Poll, ready},
};
use url::Url;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Body = BoxBody<Bytes, Error>;

/// Headers that are about one connection, and those that say who asks.
const OWN: [&str; 14] = [
    "accept-encoding",
    "authorization",
    "connection",
    "cookie",
    "forwarded",
    "host",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "set-cookie",
    "transfer-encoding",
    "upgrade",
    "x-api-key",
];

/// Send `request` to `url` with `secret`. Whoever made it named neither: its own address and
/// credentials are left out. It is sent once. Dropping the answer ends the connection.
pub async fn send(
    egress: &Egress,
    url: &Url,
    secret: &Secret,
    mut request: Request<Body>,
) -> Result<Response<Body>, Refused> {
    let (mut sender, connection) = egress.connect(url).await?;
    let connection = Connection(tokio::spawn(async move {
        let _ = connection.await;
    }));
    own(request.headers_mut());
    let headers = request.headers_mut();
    let host = &url[url::Position::BeforeHost..url::Position::AfterPort];
    let host = HeaderValue::from_str(host).map_err(|_| Refused::Address("there is no host"))?;
    headers.insert(header::HOST, host);
    // A packed answer could hide the credential.
    headers.insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("identity"),
    );
    headers.insert(secret.header.clone(), secret.value.clone());
    let path = &url[url::Position::BeforePath..url::Position::AfterQuery];
    *request.uri_mut() = (path.parse()).map_err(|_| Refused::Address("the path is not valid"))?;
    let lost = |e: hyper::Error| Refused::Lost(e.to_string());
    let answer = sender.send_request(request).await.map_err(lost)?;
    if answer.status().is_redirection() {
        return Err(Refused::Address(
            "the service sent the request on elsewhere",
        ));
    }
    let packed = answer.headers().get(header::CONTENT_ENCODING);
    if packed.is_some_and(|how| how != "identity") {
        return Err(Refused::Lost(
            "the answer is packed, which was not asked for".into(),
        ));
    }
    let forms = secret.forms();
    let (mut parts, body) = answer.into_parts();
    own(&mut parts.headers);
    let told = |value: &HeaderValue| {
        forms
            .iter()
            .any(|form| find(value.as_bytes(), form).is_some())
    };
    let telling: Vec<HeaderName> = (parts.headers.iter())
        .filter(|(_, value)| told(value))
        .map(|(name, _)| name.clone())
        .collect();
    for name in telling {
        parts.headers.remove(name);
    }
    let body = Masked {
        body,
        forms,
        held: BytesMut::new(),
        _connection: connection,
    };
    Ok(Response::from_parts(parts, body.boxed()))
}

fn own(headers: &mut HeaderMap) {
    // `Connection` names more of its own.
    let named: Vec<String> = (headers.get_all(header::CONNECTION).iter())
        .filter_map(|value| value.to_str().ok())
        .flat_map(|names| names.split(','))
        .map(|name| name.trim().to_owned())
        .collect();
    for name in OWN.into_iter().chain(named.iter().map(String::as_str)) {
        headers.remove(name);
    }
}

struct Connection(tokio::task::JoinHandle<()>);
impl Drop for Connection {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// An answer in which the credential is overwritten, also where it lies across two pieces. The
/// length stays, so everything that counts bytes still holds.
struct Masked {
    body: Incoming,
    forms: Vec<Bytes>,
    held: BytesMut,
    _connection: Connection,
}

impl hyper::body::Body for Masked {
    type Data = Bytes;
    type Error = Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Error>>> {
        let this = self.get_mut();
        loop {
            match ready!(Pin::new(&mut this.body).poll_frame(cx)) {
                None if this.held.is_empty() => return Poll::Ready(None),
                None => return Poll::Ready(Some(Ok(Frame::data(this.held.split().freeze())))),
                Some(Err(e)) => return Poll::Ready(Some(Err(e.into()))),
                Some(Ok(frame)) => {
                    // Trailers are of no use to anybody here.
                    let Ok(data) = frame.into_data() else {
                        continue;
                    };
                    this.held.extend_from_slice(&data);
                    let ready = mask(&mut this.held, &this.forms);
                    if ready > 0 {
                        let data = this.held.split_to(ready).freeze();
                        return Poll::Ready(Some(Ok(Frame::data(data))));
                    }
                }
            }
        }
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        let (more, held) = (self.body.size_hint(), self.held.len() as u64);
        let mut hint = hyper::body::SizeHint::new();
        hint.set_lower(more.lower() + held);
        if let Some(upper) = more.upper() {
            hint.set_upper(upper + held);
        }
        hint
    }
}

/// Overwrite every form in `text`, and say how much of it cannot be the start of another one.
fn mask(text: &mut [u8], forms: &[Bytes]) -> usize {
    let mut ready = text.len();
    for form in forms {
        let mut from = 0;
        while let Some(at) = find(&text[from..], form) {
            text[from + at..][..form.len()].fill(b'*');
            from += at + form.len();
        }
    }
    for form in forms {
        let longest = (form.len() - 1).min(text.len());
        let open = (1..=longest).rev().find(|n| text.ends_with(&form[..*n]));
        ready = ready.min(text.len() - open.unwrap_or(0));
    }
    ready
}

fn find(text: &[u8], what: &[u8]) -> Option<usize> {
    text.windows(what.len()).position(|part| part == what)
}
