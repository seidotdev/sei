use futures_util::{SinkExt, StreamExt};
use sei_crypto::Signer;
use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncReadExt,
    net::{TcpListener, TcpStream},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, protocol::frame::coding::CloseCode},
};

/// Spelled out, because a Space of another version signs the same words.
const PURPOSE: &str = "sei-relay-host-v1";

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn relay() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    tokio::spawn(sei_relay::serve(listener));
    at
}

async fn open(at: SocketAddr, path: &str) -> Ws {
    connect_async(format!("ws://{at}{path}")).await.unwrap().0
}

async fn next(ws: &mut Ws) -> Option<Message> {
    let said = tokio::time::timeout(Duration::from_secs(8), ws.next()).await;
    said.expect("something within 8 s")?.ok()
}

async fn bytes(ws: &mut Ws) -> Vec<u8> {
    match next(ws).await {
        Some(Message::Binary(message)) => message.into(),
        other => panic!("{other:?}"),
    }
}

/// Take the place of `signer`'s Space, with a proof made for `purpose`.
async fn register(at: SocketAddr, signer: &Signer, purpose: &str) -> (Ws, bool) {
    let mut ws = open(at, "/v1/host").await;
    let nonce = bytes(&mut ws).await;
    let proof = [&signer.public()[..], &signer.sign(purpose, &nonce)].concat();
    ws.send(Message::Binary(proof.into())).await.unwrap();
    let taken = matches!(next(&mut ws).await, Some(Message::Binary(m)) if m.is_empty());
    (ws, taken)
}

/// A device that the relay joined to the Space, and the Space's end of that.
async fn join(at: SocketAddr, space: &mut Ws, route: &str) -> (Ws, Ws) {
    let device = open(at, &format!("/v1/link/{route}")).await;
    let visitor = data_encoding::HEXLOWER.encode(&bytes(space).await);
    (device, open(at, &format!("/v1/visit/{visitor}")).await)
}

fn code(message: Option<Message>) -> Option<CloseCode> {
    match message {
        Some(Message::Close(frame)) => frame.map(|frame| frame.code),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn relay_enforces_70kb_frame_and_joins_only_who_it_was_asked_to() {
    let at = relay().await;
    let signer = Signer::generate().unwrap();
    let route = sei_link::identity::route(&signer.public());
    let nobody = open(at, &format!("/v1/link/{route}")).await;
    let mut nobody = nobody;
    assert_eq!(bytes(&mut nobody).await, b"SEI\x01\x03");
    // Another use of the same key does not give the route away.
    assert!(!register(at, &signer, "something-else").await.1);
    let (mut space, taken) = register(at, &signer, PURPOSE).await;
    assert!(taken);

    let (mut a, mut to_a) = join(at, &mut space, &route).await;
    let (mut b, mut to_b) = join(at, &mut space, &route).await;
    let whole = Message::Binary(vec![1; sei_relay::MAX_FRAME].into());
    a.send(whole.clone()).await.unwrap();
    assert_eq!(next(&mut to_a).await, Some(whole));
    to_b.send(Message::Binary(b"for b".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(bytes(&mut b).await, b"for b");
    // Too large by a byte: its sender is told, and nobody else is touched.
    let _ = a
        .send(Message::Binary(vec![1; sei_relay::MAX_FRAME + 1].into()))
        .await;
    assert_eq!(code(next(&mut a).await), Some(CloseCode::Size));
    assert_eq!(code(next(&mut to_a).await), Some(CloseCode::Normal));
    b.send(Message::Binary(b"still here".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(bytes(&mut to_b).await, b"still here");

    // Nobody can answer for the Space but whoever it told.
    assert!(
        connect_async(format!("ws://{at}/v1/visit/{}", "0".repeat(32)))
            .await
            .is_err()
    );
    // A Space that comes back replaces what is left of its old connection.
    let (mut newer, taken) = register(at, &signer, PURPOSE).await;
    assert!(taken);
    drop(space);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (mut c, mut to_c) = join(at, &mut newer, &route).await;
    c.send(Message::Binary(b"c".to_vec().into())).await.unwrap();
    assert_eq!(bytes(&mut to_c).await, b"c");
}

#[tokio::test]
async fn whoever_stays_silent_or_comes_too_often_is_let_go() {
    let at = relay().await;
    let start = Instant::now();
    // One never even asks, the other never proves who it is.
    let mut mute = TcpStream::connect(at).await.unwrap();
    let mut unproven = open(at, "/v1/host").await;
    bytes(&mut unproven).await;
    let ended = async { mute.read(&mut [0; 16]).await };
    let ended = tokio::time::timeout(Duration::from_secs(8), ended).await;
    assert!(matches!(ended, Ok(Ok(0) | Err(_))));
    assert!(!matches!(
        next(&mut unproven).await,
        Some(Message::Binary(_))
    ));
    assert!(
        start.elapsed() > Duration::from_secs(4),
        "{:?}",
        start.elapsed()
    );

    let mut open_now = Vec::new();
    while let Ok((ws, _)) = connect_async(format!("ws://{at}/v1/host")).await {
        open_now.push(ws);
        assert!(open_now.len() <= 32);
    }
    assert_eq!(open_now.len(), 32);
    // Its place is free again once it leaves.
    drop(open_now);
    tokio::time::sleep(Duration::from_millis(200)).await;
    open(at, "/v1/host").await;
}
