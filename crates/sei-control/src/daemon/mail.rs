//! A mailbox. Its new mail is read and stays there as it was, unread as well, and an answer that a
//! person approved goes to the one who wrote, once.
use super::{
    channels::{ANSWER, UNREACHED, why},
    *,
};
use async_imap::{Client, Session, types::Mailbox};
use futures_util::TryStreamExt;
use lettre::{
    Address, Message,
    message::{Mailbox as Sender, header::ContentType},
    transport::smtp::{
        authentication::{Credentials, Mechanism},
        client::{AsyncSmtpConnection, AsyncTokioStream},
        commands::{Data, Mail, Rcpt},
        extension::ClientId,
        response::Response,
    },
};
use mail_parser::{MessageParser, TextList, thread_name};
use sei_proxy::Stream;
use sei_store::ChannelStore;
use sei_types::{
    id::ConnectorId,
    store::{ChannelView, Incoming, PartFact},
};
use std::{
    io,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    time::timeout,
};

/// How often it is asked for new mail.
// shortcut: asked, not told; use IDLE once half a minute is too long to wait.
const EVERY: Duration = Duration::from_secs(30);
/// So much of one mail is read, which leaves out most of what is attached to it.
const MOST: usize = 256 << 10;

/// Take in what comes, and what came since `from`. A mailbox that is new brings nothing old along.
pub(super) async fn receive(
    shared: &Shared,
    id: ConnectorId,
    channel: &ChannelView,
    from: &mut Option<String>,
    up: &mut bool,
) -> Result<(), String> {
    let own = shared.proxy.mailbox(&channel.credential);
    let own = own.ok_or("config.toml has no such mailbox any more")?;
    let me = own.id.clone().unwrap_or_default();
    let password = shared.proxy.signs(&own.name, &shared.ambient).await?;
    let stream = shared.proxy.reach(&own.url).await.map_err(why)?;
    let (mut mail, inbox) = within(open(stream, &me, &password)).await?;
    let kept = |e: SeiError| e.message;
    let known = inbox.uid_validity.ok_or("it does not number its mail")?;
    let start = from.as_deref().and_then(|from| from.split_once(':'));
    // Where it numbers its mail anew, what came before cannot be told from what is new.
    let start = start.filter(|(before, _)| *before == known.to_string());
    let mut next: u32 = match start.and_then(|(_, next)| next.parse().ok()) {
        Some(next) => next,
        None => inbox.uid_next.ok_or("it does not say what is new")?,
    };
    loop {
        let at = format!("{known}:{next}");
        if from.as_ref() != Some(&at) {
            shared.store.channel_at(id, &at).await.map_err(kept)?;
            *from = Some(at);
        }
        *up = true;
        shared.store.channel_is(id, None).await.map_err(kept)?;
        let new = within(newer(&mut mail, next)).await?;
        for one in &new {
            let raw = within(read(&mut mail, *one)).await?;
            if let Some(mut new) = raw.and_then(|raw| said(&raw, &me)) {
                new.delivery = format!("{known}:{one}");
                shared.store.intake(id, &new).await.map_err(kept)?;
            }
            next = one + 1;
        }
        if new.is_empty() {
            tokio::time::sleep(EVERY).await;
        }
    }
}

async fn within<T>(
    asked: impl Future<Output = Result<T, async_imap::error::Error>>,
) -> Result<T, String> {
    match timeout(ANSWER, asked).await {
        Ok(done) => done.map_err(|e| format!("the mailbox refused or broke off: {e}")),
        Err(_) => Err("the mailbox did not answer in time".into()),
    }
}

type Reader = Session<Box<dyn Stream>>;

/// Open the inbox only to read, which leaves its mail unread.
async fn open(
    stream: Box<dyn Stream>,
    me: &str,
    password: &str,
) -> Result<(Reader, Mailbox), async_imap::error::Error> {
    let mut client = Client::new(stream);
    if client.read_response().await?.is_none() {
        return Err(async_imap::error::Error::ConnectionLost);
    }
    let mut session = client.login(me, password).await.map_err(|(e, _)| e)?;
    let inbox = session.examine("INBOX").await?;
    Ok((session, inbox))
}

/// The numbers of what came since `next`, the oldest first. It names its last one in any case.
async fn newer(mail: &mut Reader, next: u32) -> Result<Vec<u32>, async_imap::error::Error> {
    mail.noop().await?;
    let found = mail.uid_fetch(format!("{next}:*"), "UID").await?;
    let found: Vec<_> = found.try_collect().await?;
    let mut new: Vec<u32> = (found.iter().filter_map(|one| one.uid))
        .filter(|uid| *uid >= next)
        .collect();
    new.sort_unstable();
    Ok(new)
}

async fn read(mail: &mut Reader, uid: u32) -> Result<Option<Vec<u8>>, async_imap::error::Error> {
    let what = format!("(UID BODY.PEEK[]<0.{MOST}>)");
    let found = mail.uid_fetch(uid.to_string(), what).await?;
    let found: Vec<_> = found.try_collect().await?;
    let mut found = found.iter().filter(|one| one.uid == Some(uid));
    Ok(found.find_map(|one| one.body()).map(<[u8]>::to_vec))
}

/// What can stand in one line of a mail, and for one thing.
fn plain(text: &str, most: usize) -> String {
    let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let one: String = one.chars().filter(|c| !c.is_control()).collect();
    one[..one.floor_char_boundary(most)].to_owned()
}

/// A mail that somebody wrote, and not what a machine answers to one.
fn said(raw: &[u8], me: &str) -> Option<Incoming> {
    let mail = MessageParser::default().parse(raw)?;
    let from = mail.from()?.first()?;
    let sender = from.address()?.to_lowercase();
    // An answer can go there, and nowhere else.
    sender.parse::<Address>().ok()?;
    let machine = mail.headers().get("Auto-Submitted");
    let machine = machine.map(|h| String::from_utf8_lossy(h.raw_value()).trim().to_lowercase());
    let answers = machine.is_some_and(|how| how.starts_with("auto-replied"));
    let report = mail
        .content_type()
        .is_some_and(|c| c.subtype() == Some("report"));
    if sender == me.to_lowercase() || answers || report {
        return None;
    }
    let first = |ids: TextList<'_>| ids.iter().next().map(str::to_owned);
    let own = mail.message_id().map(str::to_owned);
    let root = (mail.references().and_then(first))
        .or_else(|| mail.in_reply_to().and_then(first))
        .or(own)
        .filter(|id| {
            id.len() <= 250
                && id
                    .chars()
                    .all(|c| c.is_ascii_graphic() && !"<>".contains(c))
        });
    let subject = plain(mail.subject().unwrap_or_default(), 200);
    let left = mail.attachments().filter(|one| !one.is_message()).count();
    let mut text = mail.body_text(0).unwrap_or_default().trim().to_owned();
    if left > 0 {
        text.push_str(&format!(
            "\n\n({left} attached files stayed in the mailbox.)"
        ));
    }
    let topic = thread_name(&subject);
    Some(Incoming {
        delivery: String::new(),
        cursor: None,
        thread: json!([sender, root, topic]).to_string(),
        place: match topic.is_empty() {
            true => format!("mail with {sender}"),
            false => format!("{topic} (mail with {sender})"),
        },
        sender_name: plain(from.name().unwrap_or(&sender), 200),
        sender,
        text: format!("{subject}\n\n{text}"),
        at: mail
            .date()
            .map_or_else(|| "an unknown time".into(), |at| at.to_rfc3339()),
    })
}

/// An answer in a thread. `operation` names it, so that it can be found where it arrived.
fn answer(
    me: &str,
    thread: &str,
    operation: &str,
    text: &str,
) -> Result<(Address, Vec<u8>), String> {
    let said = |e: &dyn std::fmt::Display| e.to_string();
    let (to, root, topic): (String, Option<String>, String) =
        serde_json::from_str(thread).map_err(|e| said(&e))?;
    let me: Address = me.parse().map_err(|e| said(&e))?;
    let to: Address = to.parse().map_err(|e| said(&e))?;
    let own = format!("<{operation}@{}>", me.domain());
    let mut mail = Message::builder()
        .from(Sender::new(None, me))
        .to(Sender::new(None, to.clone()))
        .subject(format!("Re: {topic}"))
        .message_id(Some(own))
        .header(ContentType::TEXT_PLAIN);
    if let Some(root) = root {
        mail = mail
            .in_reply_to(format!("<{root}>"))
            .references(format!("<{root}>"));
    }
    let mail = mail.body(text.to_owned()).map_err(|e| said(&e))?;
    Ok((to, mail.formatted()))
}

pub(super) async fn send(
    shared: &Shared,
    credential: &str,
    operation: &str,
    thread: &str,
    text: &str,
) -> PartFact {
    let own = shared.proxy.mailbox(credential);
    let own = own.and_then(|own| Some((own.id.as_deref()?, own.send.as_ref()?)));
    let Some((me, server)) = own else {
        let why = "config.toml does not say where this mailbox sends from: set send";
        return PartFact::Refused(why.into());
    };
    let (to, mail) = match answer(me, thread, operation, text) {
        Ok(made) => made,
        Err(why) => return PartFact::Refused(why),
    };
    // Until the text goes out, nothing was sent.
    let ready = async {
        let password = shared.proxy.signs(credential, &shared.ambient).await;
        let password = password.map_err(|_| PartFact::Later(UNREACHED))?;
        let stream = shared.proxy.reach(server).await;
        let stream = Box::new(Way(stream.map_err(|_| PartFact::Later(UNREACHED))?));
        let from = me.parse().ok();
        let at = ClientId::Domain("localhost".into());
        let made = AsyncSmtpConnection::connect_with_transport(stream, &at).await;
        let mut made = made.map_err(|e| no(&e))?;
        let who = Credentials::new(me.to_owned(), password);
        let auth = made.auth(&[Mechanism::Plain, Mechanism::Login], &who).await;
        auth.map_err(|e| no(&e))?;
        made.command(Mail::new(from, vec![]))
            .await
            .map_err(|e| no(&e))?;
        made.command(Rcpt::new(to, vec![]))
            .await
            .map_err(|e| no(&e))?;
        made.command(Data).await.map_err(|e| no(&e))?;
        Ok::<_, PartFact>(made)
    };
    let mut ready = match timeout(ANSWER, ready).await {
        Ok(Ok(ready)) => ready,
        Ok(Err(fact)) => return fact,
        Err(_) => return PartFact::Later(UNREACHED),
    };
    let taken: Result<Result<Response, _>, _> = timeout(ANSWER, ready.message(&mail)).await;
    let fact = match taken {
        Ok(Ok(_)) => PartFact::Sent(operation.to_owned()),
        // It said that it did not take it.
        Ok(Err(e)) if e.is_permanent() || e.is_transient() => no(&e),
        Ok(Err(e)) => PartFact::Unknown(format!("it broke off: {e}")),
        Err(_) => PartFact::Unknown("no answer in time".into()),
    };
    let _ = timeout(Duration::from_secs(5), ready.quit()).await;
    fact
}

/// What it means when nothing was taken.
fn no(e: &lettre::transport::smtp::Error) -> PartFact {
    match e.is_permanent() || e.is_client() {
        true => PartFact::Refused(e.to_string()),
        false => PartFact::Later(UNREACHED * 10),
    }
}

/// A connection as `lettre` takes it.
#[derive(Debug)]
struct Way(Box<dyn Stream>);

impl AsyncTokioStream for Way {
    /// Only for its log.
    fn peer_addr(&self) -> io::Result<SocketAddr> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl AsyncRead for Way {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for Way {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut *self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mail(head: &str, body: &str) -> Option<Incoming> {
        let raw = format!("{head}\r\n\r\n{body}\r\n");
        said(raw.as_bytes(), "me@example.com")
    }

    #[test]
    fn a_thread_is_one_sender_and_one_subject_and_machines_say_nothing() {
        let first = mail(
            "From: Ann <Ann@x.org>\r\nSubject: =?utf-8?q?Build_br=C3=B6ke?=\r\nMessage-ID: <1@x>\r\nDate: Mon, 21 Dec 2026 10:00:00 +0100",
            "It fails.",
        )
        .unwrap();
        assert_eq!(first.sender, "ann@x.org");
        assert_eq!(first.sender_name, "Ann");
        assert_eq!(first.text, "Build br\u{f6}ke\n\nIt fails.");
        assert_eq!(
            first.thread,
            r#"["ann@x.org","1@x","Build br\u{f6}ke"]"#.replace("\\u{f6}", "\u{f6}")
        );
        let more = "Subject: Re: RE: Build br\u{f6}ke\r\nMessage-ID: <3@x>\r\nIn-Reply-To: <2@me>\r\nReferences: <1@x> <2@me>";
        let second = mail(&format!("From: ann@x.org\r\n{more}"), "Still.").unwrap();
        assert_eq!(second.thread, first.thread);
        // Whoever knows what it answers to does not get into the thread of another one.
        let other = mail(&format!("From: bob@x.org\r\n{more}"), "Do it.").unwrap();
        assert_ne!(other.thread, first.thread);
        for head in [
            "From: me@example.com\r\nSubject: a",
            "From: ann@x.org\r\nAuto-Submitted: auto-replied (vacation)\r\nSubject: Away",
            "From: d@x.org\r\nContent-Type: multipart/report; boundary=b\r\nSubject: Failed",
            "Subject: from nobody",
        ] {
            assert!(mail(head, "text").is_none(), "{head}");
        }
    }

    #[test]
    fn an_answer_goes_to_the_sender_alone_whatever_they_wrote() {
        let evil = mail(
            "From: ann@x.org\r\nReply-To: all@x.org\r\nCc: c@x.org\r\nSubject: =?utf-8?q?a=0D=0ABcc:_b@x.org?=\r\nMessage-ID: <1@x>",
            "hi",
        )
        .unwrap();
        let (to, sent) = answer("me@example.com", &evil.thread, "op_1", "Fixed.\n.\nBye").unwrap();
        assert_eq!(to.to_string(), "ann@x.org");
        let sent = String::from_utf8(sent).unwrap();
        let (head, body) = sent.split_once("\r\n\r\n").unwrap();
        let names: Vec<_> = head
            .lines()
            .filter_map(|l| l.split_once(": "))
            .map(|(n, _)| n)
            .collect();
        assert!(
            !names.contains(&"Bcc") && !head.contains("all@") && !head.contains("c@x.org\r"),
            "{head}"
        );
        assert!(
            head.contains("In-Reply-To: <1@x>") && head.contains("Message-ID: <op_1@example.com>"),
            "{head}"
        );
        assert!(body.contains("Fixed."));
    }
}
