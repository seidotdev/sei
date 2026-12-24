//! The pages of a workspace's own services, for whoever is not at this machine. The connection
//! becomes one to the service, byte for byte, so whatever a browser does with it works.
use super::*;
use http_body_util::BodyExt;
use hyper::{Request, Response, StatusCode, body::Incoming, header};
use hyper_util::rt::TokioIo;
use std::net::{Ipv4Addr, Ipv6Addr};
use tokio::{io::copy_bidirectional, net::TcpStream, sync::Semaphore};

pub(super) const LIST: &str = "workspace.previews";
/// What a connection is asked to become.
const TUNNEL: &str = "sei-preview";
/// A browser opens several for one page.
static OPEN: Semaphore = Semaphore::const_new(64);
/// How often it is asked again whether that is still allowed.
const TRUST: Duration = Duration::from_secs(2);

/// `GET /previews/{workspace}/{port}` with `Upgrade: sei-preview`.
pub(super) async fn serve(
    shared: &Arc<Shared>,
    caller: Caller,
    place: &str,
    request: Request<Incoming>,
) -> Response<interaction::Body> {
    let opened = open(shared, caller, place, request).await;
    opened.unwrap_or_else(|e| interaction::refused(&e))
}

async fn open(
    shared: &Arc<Shared>,
    caller: Caller,
    place: &str,
    mut request: Request<Incoming>,
) -> Result<Response<interaction::Body>, SeiError> {
    let invalid = |why| error(ErrorCode::InvalidParams, why);
    let asked = request.headers().get(header::UPGRADE);
    if asked.is_none_or(|to| to.as_bytes() != TUNNEL.as_bytes()) {
        return Err(invalid(
            "a preview is a connection: ask with `Upgrade: sei-preview`",
        ));
    }
    let (workspace, port) = (place.split_once('/'))
        .and_then(|(workspace, port)| Some((workspace.to_owned(), port.parse().ok()?)))
        .ok_or_else(|| invalid("use /previews/<workspace_id>/<port>"))?;
    allowed(shared, caller, &workspace, port).await?;
    let place = OPEN.try_acquire().map_err(|_| {
        error(
            ErrorCode::RateLimited,
            "too many preview connections are open; close a page",
        )
    })?;
    let mut service = match TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await {
        Ok(there) => there,
        Err(_) => (TcpStream::connect((Ipv6Addr::LOCALHOST, port)).await).map_err(|_| {
            let why = "that service does not answer; it may still be starting";
            error(ErrorCode::HostUnreachable, why)
        })?,
    };
    let becomes = hyper::upgrade::on(&mut request);
    let shared = shared.clone();
    tokio::spawn(async move {
        let _place = place;
        let Ok(client) = becomes.await else { return };
        let mut client = TokioIo::new(client);
        let mut closing = shared.closing.subscribe();
        let still = async {
            loop {
                tokio::time::sleep(TRUST).await;
                if allowed(&shared, caller, &workspace, port).await.is_err() {
                    return;
                }
            }
        };
        tokio::select! {
            _ = copy_bidirectional(&mut client, &mut service) => {}
            () = still => {}
            _ = closing.wait_for(|closing| *closing) => {}
        }
    });
    let mut answer = interaction::json_body(StatusCode::SWITCHING_PROTOCOLS, &Value::Null);
    *answer.body_mut() = http_body_util::Empty::new()
        .map_err(|never| match never {})
        .boxed_unsync();
    let headers = answer.headers_mut();
    headers.remove(header::CONTENT_TYPE);
    headers.insert(
        header::CONNECTION,
        header::HeaderValue::from_static("upgrade"),
    );
    headers.insert(header::UPGRADE, header::HeaderValue::from_static(TUNNEL));
    Ok(answer)
}

/// Only for a service that this workspace runs, that its Owner approved, and that says it has a
/// page: not for whatever else listens on this machine.
async fn allowed(
    shared: &Arc<Shared>,
    caller: Caller,
    workspace: &str,
    port: u16,
) -> Result<(), SeiError> {
    let mut params = json!({ "workspace_id": workspace });
    view(shared, caller, LIST, &mut params).await?;
    let previews = shared.workspaces.previews(workspace_id(&params)?).await?;
    match previews.iter().any(|preview| preview["port"] == port) {
        true => Ok(()),
        false => Err(error(
            ErrorCode::InvalidParams,
            "no service with a preview at that port runs in this workspace",
        )),
    }
}
