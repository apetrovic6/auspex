use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

use super::*;

const PASSWORD: &str = "test-only-smtp-password";
const BODY: &str = "body-secret https://example.com/verify?token=link-secret";

fn config(port: u16, tls: Encryption) -> EmailSettings {
    EmailSettings {
        transport: Some(Transport::Smtp),
        from: "Example <sender@example.com>".to_owned(),
        smtp: Some(SmtpSettings {
            host: "localhost".to_owned(),
            port,
            tls,
            username: None,
            password: None,
            ca_pem: None,
            timeout_seconds: 1,
        }),
    }
}

fn message() -> Message {
    Message {
        to: "recipient@example.net".to_owned(),
        subject: "Verify email".to_owned(),
        body: BODY.to_owned(),
    }
}

#[test]
fn plaintext_requires_an_explicit_raw_development_profile() {
    for profile in [
        None,
        Some(""),
        Some("production"),
        Some("staging"),
        Some("Local"),
    ] {
        assert!(
            config(25, Encryption::None).build(profile).is_err(),
            "{profile:?}"
        );
    }
    for profile in [Some("local"), Some("test")] {
        assert!(config(25, Encryption::None).build(profile).is_ok());
    }
    assert!(config(465, Encryption::Implicit).build(None).is_ok());
    assert!(
        config(587, Encryption::Starttls)
            .build(Some("production"))
            .is_ok()
    );
    assert!(EmailSettings::default().build(Some("test")).is_err());
}

#[test]
fn invalid_configuration_is_refused_without_printing_values() {
    let valid = serde_json::json!({"transport":"smtp", "from":"sender@example.com", "smtp": {"host":"localhost", "port":587, "tls":"starttls"}});
    for bad in [
        serde_json::json!({"transport":"bogus"}),
        serde_json::json!({"transport":"smtp", "from":"sender@example.com", "smtp":{"port":587,"tls":"starttls"}}),
        serde_json::json!({"transport":"smtp", "smtp":{"host":"localhost","port":65536,"tls":"starttls"}}),
        serde_json::json!({"transport":"smtp", "extra":"bad"}),
    ] {
        assert!(serde_json::from_value::<EmailSettings>(bad).is_err());
    }
    for (field, value) in [
        ("host", serde_json::json!("")),
        ("port", serde_json::json!(0)),
        ("timeout_seconds", serde_json::json!(0)),
        ("timeout_seconds", serde_json::json!(301)),
        ("password", serde_json::json!(PASSWORD)),
        ("unknown", serde_json::json!(true)),
        ("password_path", serde_json::json!("/obsolete/path")),
        ("ca_path", serde_json::json!("/obsolete/path")),
    ] {
        let mut bad = valid.clone();
        bad["smtp"][field] = value;
        if field == "password" {
            bad["smtp"]["username"] = serde_json::json!("smtp-user");
            bad["smtp"]["password"] = serde_json::json!("");
        }
        let result = serde_json::from_value::<EmailSettings>(bad);
        if let Ok(config) = result {
            assert!(config.build(Some("test")).is_err(), "{field}");
        }
    }
    for from in [
        "",
        "bad",
        "Sender\r\nBcc: victim@example.org <sender@example.com>",
    ] {
        let mut bad = config(587, Encryption::Starttls);
        bad.from = from.to_owned();
        assert!(bad.build(Some("test")).is_err());
    }
    let mut bad = config(587, Encryption::Starttls);
    bad.smtp.as_mut().unwrap().ca_pem = Some("not a certificate".to_owned());
    assert!(bad.build(Some("test")).is_err());
    let mut log = EmailSettings {
        transport: Some(Transport::Log),
        ..Default::default()
    };
    assert!(log.build(Some("test")).is_ok());
    assert!(log.build(None).is_err());
    log.smtp = config(25, Encryption::None).smtp;
    assert!(log.build(Some("test")).is_err());
}

#[tokio::test]
async fn header_injection_is_refused_before_connecting() {
    let mailer = config(1, Encryption::None).build(Some("test")).unwrap();
    for (to, subject) in [
        ("recipient@example.net\r\nBcc: victim@example.org", "Verify"),
        ("recipient@example.net", "Verify\r\nBcc: victim@example.org"),
    ] {
        let error = mailer
            .send(&Message {
                to: to.to_owned(),
                subject: subject.to_owned(),
                body: BODY.to_owned(),
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("invalid message headers"));
    }
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

async fn line(stream: &mut BufReader<Box<dyn Stream>>) -> String {
    let mut value = String::new();
    assert_ne!(stream.read_line(&mut value).await.unwrap(), 0);
    value
}

async fn reply(stream: &mut BufReader<Box<dyn Stream>>, text: &str) {
    stream.write_all(text.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
}

async fn sink(
    listener: TcpListener,
    mode: Encryption,
    tls: TlsAcceptor,
    refusal: Option<u16>,
    slow: bool,
) -> String {
    let (socket, _) = listener.accept().await.unwrap();
    let stream: Box<dyn Stream> = if mode == Encryption::Implicit {
        Box::new(tls.accept(socket).await.unwrap())
    } else {
        Box::new(socket)
    };
    let mut stream = BufReader::new(stream);
    if slow {
        tokio::time::sleep(Duration::from_millis(600)).await;
    }
    reply(&mut stream, "220 localhost ESMTP\r\n").await;
    let mut authenticated = false;
    let mut delivered = String::new();
    loop {
        let command = line(&mut stream).await;
        if command.starts_with("EHLO ") {
            assert_eq!(command, "EHLO example.com\r\n");
            if slow {
                tokio::time::sleep(Duration::from_millis(600)).await;
            }
            reply(
                &mut stream,
                "250-localhost\r\n250-STARTTLS\r\n250 AUTH PLAIN\r\n",
            )
            .await;
        } else if command == "STARTTLS\r\n" {
            assert_eq!(mode, Encryption::Starttls);
            reply(&mut stream, "220 begin TLS\r\n").await;
            assert_eq!(stream.buffer(), b"");
            stream = BufReader::new(Box::new(tls.accept(stream.into_inner()).await.unwrap()));
        } else if let Some(auth) = command.strip_prefix("AUTH PLAIN ") {
            let credentials = STANDARD.decode(auth.trim()).unwrap();
            assert_eq!(credentials, format!("\0smtp-user\0{PASSWORD}").as_bytes());
            authenticated = true;
            reply(&mut stream, "235 authenticated\r\n").await;
        } else if command.starts_with("MAIL FROM:") {
            assert!(authenticated);
            assert!(command.contains("<sender@example.com>"));
            if let Some(code) = refusal {
                reply(&mut stream, &format!("{code} {PASSWORD} {BODY}\r\n")).await;
                return String::new();
            }
            reply(&mut stream, "250 ok\r\n").await;
        } else if command.starts_with("RCPT TO:") {
            assert!(command.contains("<recipient@example.net>"));
            reply(&mut stream, "250 ok\r\n").await;
        } else if command == "DATA\r\n" {
            reply(&mut stream, "354 send data\r\n").await;
            loop {
                let row = line(&mut stream).await;
                if row == ".\r\n" {
                    break;
                }
                delivered.push_str(&row);
            }
            reply(&mut stream, "250 queued\r\n").await;
        } else if command == "QUIT\r\n" {
            reply(&mut stream, "221 bye\r\n").await;
            return delivered;
        } else {
            panic!("unexpected SMTP command");
        }
    }
}

fn certificate() -> (String, TlsAcceptor) {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let pem = certified.cert.pem();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![certified.cert.der().clone()], key.into())
    .unwrap();
    (pem, TlsAcceptor::from(Arc::new(tls)))
}

async fn conversation(
    mode: Encryption,
    refusal: Option<u16>,
    slow: bool,
) -> (Result<(), MailError>, String) {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let (pem, tls) = certificate();
    let settings = loaded_email(listener.local_addr().unwrap().port(), mode, &pem);
    let mailer = settings.build(Some("test")).unwrap();
    let server = tokio::spawn(sink(listener, mode, tls, refusal, slow));
    let result = tokio::time::timeout(Duration::from_secs(3), mailer.send(&message()))
        .await
        .expect("outer deadline must bound the entire exchange");
    if slow {
        server.abort();
        let _ = server.await;
        return (result, String::new());
    }
    let delivered = server.await.unwrap();
    (result, delivered)
}

#[tokio::test]
async fn smtp_delivers_envelope_headers_body_and_auth_over_all_three_modes() {
    for mode in [Encryption::None, Encryption::Starttls, Encryption::Implicit] {
        let (result, mail) = conversation(mode, None, false).await;
        result.unwrap();
        for header in [
            "From: Example <sender@example.com>",
            "To: recipient@example.net",
            "Subject: Verify email",
            "Date: ",
            "MIME-Version: 1.0",
            "Content-Type: text/plain; charset=utf-8",
        ] {
            assert!(mail.contains(header), "missing {header}: {mail}");
        }
        assert!(mail.contains(BODY));
        let message_id = mail
            .lines()
            .find(|line| line.starts_with("Message-ID: "))
            .unwrap();
        assert!(message_id.ends_with("@example.com>"), "{message_id}");
    }
}

#[tokio::test]
async fn relay_refusals_are_classified_but_never_echoed() {
    for (code, class, permanent) in [(450, "transient", false), (550, "permanent", true)] {
        let (result, _) = conversation(Encryption::Starttls, Some(code), false).await;
        let error = result.unwrap_err();
        assert!(error.to_string().contains(class), "{error}");
        assert_eq!(error.is_permanent(), permanent, "{error}");
        for secret in [PASSWORD, BODY, "link-secret", "body-secret"] {
            assert!(!error.to_string().contains(secret), "leaked secret");
        }
    }
}

#[tokio::test]
async fn total_timeout_bounds_a_relay_that_stalls_across_commands() {
    // The relay stalls 600 ms before its greeting and 600 ms before its EHLO reply: 1.2 s together,
    // past the 1 s total timeout, which wraps the whole delivery. The "timed out" error is the real
    // assertion. The elapsed bound only catches a timeout that fires far too late. It is loose on
    // purpose: on a busy 2-vCPU CI slot this took over 2.1 s against the old 1.6 s bound.
    let started = std::time::Instant::now();
    let (result, _) = conversation(Encryption::None, None, true).await;
    assert!(result.unwrap_err().to_string().contains("timed out"));
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn a_completely_silent_relay_is_bounded() {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let mailer = config(listener.local_addr().unwrap().port(), Encryption::None)
        .build(Some("test"))
        .unwrap();
    let server = tokio::spawn(async move {
        let (_socket, _) = listener.accept().await.unwrap();
        std::future::pending::<()>().await;
    });
    let result = tokio::time::timeout(Duration::from_secs(3), mailer.send(&message())).await;
    server.abort();
    let _ = server.await;
    let error = result
        .expect("silent relay must not stall the sender")
        .unwrap_err()
        .to_string();
    for secret in [PASSWORD, BODY, "link-secret"] {
        assert!(!error.contains(secret));
    }
}

#[tokio::test]
async fn failures_before_the_message_is_handed_over_are_known_undelivered() {
    // RT-96: the sender deletes a link only when the transport knows the relay never had it.
    let refused = config(1, Encryption::None)
        .build(Some("test"))
        .unwrap()
        .send(&Message {
            to: "recipient@example.net\r\nBcc: victim@example.org".to_owned(),
            subject: "Verify".to_owned(),
            body: BODY.to_owned(),
        })
        .await
        .unwrap_err();
    assert!(!refused.may_have_been_delivered(), "{refused}");

    let closed = {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        listener.local_addr().unwrap().port()
    };
    let unreachable = config(closed, Encryption::None)
        .build(Some("test"))
        .unwrap()
        .send(&message())
        .await
        .unwrap_err();
    assert!(
        !unreachable.may_have_been_delivered(),
        "connection refused: {unreachable}"
    );

    let (stalled, _) = conversation(Encryption::None, None, true).await;
    let stalled = stalled.unwrap_err();
    assert!(stalled.to_string().contains("timed out"), "{stalled}");
    assert!(
        !stalled.may_have_been_delivered(),
        "stalled before MAIL FROM: {stalled}"
    );
}

/// What [`relay_that_answers`] does once it has the whole message.
enum AfterTheMessage {
    /// Hangs up instead of the final reply.
    HangUp,
    /// Goes silent until the client's deadline.
    Silent,
    /// Replies with this line.
    Reply(&'static str),
}

/// A plaintext relay that answers RCPT TO with `rcpt` and accepts every other command; given
/// the whole message, it does `after`.
async fn relay_that_answers(rcpt: &'static str, after: AfterTheMessage) -> MailError {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let mailer = config(listener.local_addr().unwrap().port(), Encryption::None)
        .build(Some("test"))
        .unwrap();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream: BufReader<Box<dyn Stream>> = BufReader::new(Box::new(socket));
        reply(&mut stream, "220 localhost ESMTP\r\n").await;
        loop {
            let mut command = String::new();
            if stream.read_line(&mut command).await.unwrap_or(0) == 0 {
                return;
            }
            if command.starts_with("RCPT TO:") {
                reply(&mut stream, rcpt).await;
            } else if command == "DATA\r\n" {
                reply(&mut stream, "354 send data\r\n").await;
                while line(&mut stream).await != ".\r\n" {}
                match after {
                    AfterTheMessage::HangUp => return,
                    AfterTheMessage::Silent => std::future::pending::<()>().await,
                    AfterTheMessage::Reply(text) => reply(&mut stream, text).await,
                }
            } else {
                reply(&mut stream, "250 ok\r\n").await;
            }
        }
    });
    let result = tokio::time::timeout(Duration::from_secs(3), mailer.send(&message()))
        .await
        .expect("the client's deadline bounds the exchange");
    server.abort();
    let _ = server.await;
    result.unwrap_err()
}

#[tokio::test]
async fn failures_once_the_message_is_handed_over_are_ambiguous() {
    // RT-96 (security recheck of #129, R1-LOW-1): a relay that took the message and gave no
    // reply may deliver it, so these failures must not let the sender forget the link.
    let hung_up = relay_that_answers("250 ok\r\n", AfterTheMessage::HangUp).await;
    assert!(!hung_up.is_permanent(), "{hung_up}");
    assert!(
        hung_up.may_have_been_delivered(),
        "hung up after the message: {hung_up}"
    );
    let silent = relay_that_answers("250 ok\r\n", AfterTheMessage::Silent).await;
    assert!(silent.to_string().contains("timed out"), "{silent}");
    assert!(
        silent.may_have_been_delivered(),
        "silent after the message: {silent}"
    );
}

#[tokio::test]
async fn a_relay_that_replies_with_a_refusal_did_not_take_the_message() {
    // RT-96 fix round 1 (review of #131, LOW-1): a 4xx or 5xx reply, at any command or to the
    // message itself, means the relay did not take it (RFC 5321). Counting it as possibly
    // delivered let a throttling or greylisting relay spend an account's links and drop its
    // request. The class (transient, permanent) is kept for the retry decision.
    let (at_mail, _) = conversation(Encryption::Starttls, Some(450), false).await;
    let at_mail = at_mail.unwrap_err();
    assert!(
        !at_mail.may_have_been_delivered(),
        "450 at MAIL FROM: {at_mail}"
    );
    assert!(!at_mail.is_permanent(), "{at_mail}");
    for (rcpt, after, permanent, case) in [
        (
            "451 4.7.1 greylisted\r\n",
            AfterTheMessage::HangUp,
            false,
            "451 at RCPT TO",
        ),
        (
            "550 5.1.1 no such user\r\n",
            AfterTheMessage::HangUp,
            true,
            "550 at RCPT TO",
        ),
        (
            "250 ok\r\n",
            AfterTheMessage::Reply("451 4.3.0 try later\r\n"),
            false,
            "451 after the message",
        ),
        (
            "250 ok\r\n",
            AfterTheMessage::Reply("554 5.7.1 rejected\r\n"),
            true,
            "554 after the message",
        ),
    ] {
        let refused = relay_that_answers(rcpt, after).await;
        assert!(!refused.may_have_been_delivered(), "{case}: {refused}");
        assert_eq!(refused.is_permanent(), permanent, "{case}: {refused}");
    }
}

mod adversarial {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use accounts::mail::{
        EmailSettings, Encryption, Mailer, Message, Password, SmtpSettings, Transport,
    };
    use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    const PASSWORD: &str = "review-only-smtp-password";
    const BODY: &str = "body-secret https://example.com/verify?token=link-secret";

    trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
    impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Script {
        /// EHLO without STARTTLS.
        NoStarttlsOffered,
        /// STARTTLS answered 454.
        Starttls454,
        /// STARTTLS answered 220, then the relay never completes the handshake.
        StallHandshake,
        /// Normal, honest relay (with or without SMTPUTF8).
        Normal {
            smtputf8: bool,
        },
        /// Accepts DATA with 250, then never answers QUIT.
        StallOnQuit,
        StallBeforeDataReply,
        /// After greeting, drips one byte of a never-ending multiline EHLO reply every 100 ms.
        SlowDrip,
        /// Refuse at a stage with a response echoing secrets.
        Refuse {
            stage: &'static str,
            code: u16,
        },
    }

    #[derive(Default, Debug)]
    struct Log {
        /// (command, `after_tls`)
        commands: Vec<(String, bool)>,
        data: String,
        data_accepted: bool,
    }

    fn certificate(names: &[&str]) -> (String, TlsAcceptor) {
        let certified = rcgen::generate_simple_self_signed(
            names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>(),
        )
        .unwrap();
        let pem = certified.cert.pem();
        let key =
            rustls::pki_types::PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der());
        let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key.into())
        .unwrap();
        (pem, TlsAcceptor::from(Arc::new(tls)))
    }

    async fn reply(stream: &mut BufReader<Box<dyn Stream>>, text: &str) {
        let _ = stream.write_all(text.as_bytes()).await;
        let _ = stream.flush().await;
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Keep the scripted SMTP state transitions together"
    )]
    async fn server(
        listener: TcpListener,
        implicit: bool,
        tls: TlsAcceptor,
        script: Script,
        log: Arc<Mutex<Log>>,
    ) {
        let Ok((socket, _)) = listener.accept().await else {
            return;
        };
        let mut secure = implicit;
        let stream: Box<dyn Stream> = if implicit {
            match tls.accept(socket).await {
                Ok(s) => Box::new(s),
                Err(_) => return,
            }
        } else {
            Box::new(socket)
        };
        let mut stream = BufReader::new(stream);
        reply(&mut stream, "220 localhost ESMTP\r\n").await;
        loop {
            let mut command = String::new();
            match stream.read_line(&mut command).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            log.lock().unwrap().commands.push((command.clone(), secure));
            let refuse = |stage: &str| match script {
                Script::Refuse { stage: s, code } if s == stage => {
                    Some(format!("{code} relay says {PASSWORD} {BODY}\r\n"))
                }
                _ => None,
            };
            if command.starts_with("EHLO ") {
                if let Some(r) = refuse("EHLO") {
                    reply(&mut stream, &r).await;
                    continue;
                }
                if script == Script::SlowDrip {
                    stream.write_all(b"250-localhost\r\n").await.ok();
                    loop {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        if stream.write_all(b"2").await.is_err() {
                            return;
                        }
                        stream.flush().await.ok();
                    }
                }
                let mut ext = String::from("250-localhost\r\n");
                if !matches!(script, Script::NoStarttlsOffered) && !secure {
                    ext.push_str("250-STARTTLS\r\n");
                }
                if matches!(script, Script::Normal { smtputf8: true }) {
                    ext.push_str("250-SMTPUTF8\r\n");
                }
                ext.push_str("250-8BITMIME\r\n250 AUTH PLAIN LOGIN\r\n");
                reply(&mut stream, &ext).await;
            } else if command == "STARTTLS\r\n" {
                match script {
                    Script::Starttls454 => reply(&mut stream, "454 TLS not available\r\n").await,
                    Script::StallHandshake => {
                        reply(&mut stream, "220 go ahead\r\n").await;
                        std::future::pending::<()>().await;
                    }
                    _ => {
                        reply(&mut stream, "220 go ahead\r\n").await;
                        let inner = stream.into_inner();
                        match tls.accept(inner).await {
                            Ok(s) => stream = BufReader::new(Box::new(s)),
                            Err(_) => return,
                        }
                        secure = true;
                    }
                }
            } else if command.starts_with("AUTH ") {
                if let Some(r) = refuse("AUTH") {
                    reply(&mut stream, &r).await;
                    continue;
                }
                reply(&mut stream, "235 ok\r\n").await;
            } else if command.starts_with("MAIL FROM:") {
                if let Some(r) = refuse("MAIL") {
                    reply(&mut stream, &r).await;
                    continue;
                }
                reply(&mut stream, "250 ok\r\n").await;
            } else if command.starts_with("RCPT TO:") {
                if let Some(r) = refuse("RCPT") {
                    reply(&mut stream, &r).await;
                    continue;
                }
                reply(&mut stream, "250 ok\r\n").await;
            } else if command == "DATA\r\n" {
                reply(&mut stream, "354 go\r\n").await;
                loop {
                    let mut row = String::new();
                    if stream.read_line(&mut row).await.unwrap_or(0) == 0 {
                        return;
                    }
                    if row == ".\r\n" {
                        break;
                    }
                    log.lock().unwrap().data.push_str(&row);
                }
                if let Some(r) = refuse("DATA") {
                    reply(&mut stream, &r).await;
                    continue;
                }
                if script == Script::StallBeforeDataReply {
                    std::future::pending::<()>().await;
                }
                log.lock().unwrap().data_accepted = true;
                reply(&mut stream, "250 queued as 1\r\n").await;
            } else if command == "QUIT\r\n" {
                if script == Script::StallOnQuit {
                    std::future::pending::<()>().await;
                }
                reply(&mut stream, "221 bye\r\n").await;
                return;
            } else if command == "RSET\r\n" {
                reply(&mut stream, "250 ok\r\n").await;
            } else {
                reply(&mut stream, "500 what\r\n").await;
            }
        }
    }

    struct Run {
        result: Result<(), String>,
        elapsed: Duration,
        log: Log,
    }

    #[allow(clippy::too_many_arguments)]
    async fn run(
        tls: Encryption,
        script: Script,
        host: &str,
        cert_names: &[&str],
        use_ca: bool,
        to: &str,
        timeout_seconds: u64,
    ) -> Run {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (pem, acceptor) = certificate(cert_names);
        let settings = EmailSettings {
            transport: Some(Transport::Smtp),
            from: "Example <sender@example.com>".to_owned(),
            smtp: Some(SmtpSettings {
                host: host.to_owned(),
                port,
                tls,
                username: Some("smtp-user".to_owned()),
                password: Some(Password::new(PASSWORD.to_owned())),
                ca_pem: (use_ca && tls != Encryption::None).then_some(pem),
                timeout_seconds,
            }),
        };
        let mailer = settings.build(Some("test")).unwrap();
        let log = Arc::new(Mutex::new(Log::default()));
        let srv = tokio::spawn(server(
            listener,
            tls == Encryption::Implicit,
            acceptor,
            script,
            log.clone(),
        ));
        let started = Instant::now();
        let message = Message {
            to: to.to_owned(),
            subject: "Verify email".to_owned(),
            body: BODY.to_owned(),
        };
        let result = tokio::time::timeout(Duration::from_secs(20), mailer.send(&message))
            .await
            .expect("probe hard deadline")
            .map_err(|e| e.to_string());
        let elapsed = started.elapsed();
        tokio::time::sleep(Duration::from_millis(100)).await;
        srv.abort();
        let _ = srv.await;
        let log = std::mem::take(&mut *log.lock().unwrap());
        Run {
            result,
            elapsed,
            log,
        }
    }

    fn assert_secret_free(error: &str) {
        for s in [PASSWORD, BODY, "link-secret", "body-secret", "relay says"] {
            assert!(!error.contains(s), "leaked {s:?} in {error:?}");
        }
    }

    fn plaintext_commands(log: &Log) -> Vec<String> {
        log.commands
            .iter()
            .filter(|(_, tls)| !tls)
            .map(|(c, _)| c.clone())
            .collect()
    }

    #[tokio::test]
    async fn p01_starttls_not_offered_refuses_without_auth_or_mail() {
        let r = run(
            Encryption::Starttls,
            Script::NoStarttlsOffered,
            "localhost",
            &["localhost"],
            true,
            "rcpt@example.net",
            5,
        )
        .await;
        assert!(r.result.is_err());
        assert!(
            plaintext_commands(&r.log)
                .iter()
                .all(|c| c.starts_with("EHLO") || c.starts_with("QUIT"))
        );
    }

    #[tokio::test]
    async fn p02_starttls_454_refuses_without_auth_or_mail() {
        let r = run(
            Encryption::Starttls,
            Script::Starttls454,
            "localhost",
            &["localhost"],
            true,
            "rcpt@example.net",
            5,
        )
        .await;
        assert!(r.result.is_err());
        assert!(
            plaintext_commands(&r.log)
                .iter()
                .all(|c| c.starts_with("EHLO")
                    || c.starts_with("STARTTLS")
                    || c.starts_with("QUIT"))
        );
    }

    #[tokio::test]
    async fn p03_starttls_upgrade_failure_does_not_downgrade() {
        let r = run(
            Encryption::Starttls,
            Script::StallHandshake,
            "localhost",
            &["localhost"],
            true,
            "rcpt@example.net",
            5,
        )
        .await;
        assert!(r.result.is_err());
        assert!(
            plaintext_commands(&r.log)
                .iter()
                .all(|c| c.starts_with("EHLO") || c.starts_with("STARTTLS"))
        );
    }

    #[tokio::test]
    async fn p04_tls_hostname_mismatch_is_refused_even_with_ca_path() {
        for mode in [Encryption::Implicit, Encryption::Starttls] {
            let r = run(
                mode,
                Script::Normal { smtputf8: false },
                "localhost",
                &["other.example"],
                true,
                "rcpt@example.net",
                5,
            )
            .await;
            assert!(r.result.is_err());
            assert!(
                r.log.commands.iter().all(|(c, tls)| !tls || c.is_empty()),
                "no command over a mismatched TLS session"
            );
            assert!(
                !r.log
                    .commands
                    .iter()
                    .any(|(c, _)| c.starts_with("AUTH") || c.starts_with("MAIL"))
            );
        }
    }

    #[tokio::test]
    async fn p05_untrusted_self_signed_without_ca_path_is_refused() {
        for mode in [Encryption::Implicit, Encryption::Starttls] {
            let r = run(
                mode,
                Script::Normal { smtputf8: false },
                "localhost",
                &["localhost"],
                false,
                "rcpt@example.net",
                5,
            )
            .await;
            assert!(r.result.is_err());
            assert!(
                !r.log
                    .commands
                    .iter()
                    .any(|(c, _)| c.starts_with("AUTH") || c.starts_with("MAIL"))
            );
        }
    }

    #[tokio::test]
    async fn p06_ip_literal_host_needs_ip_san() {
        let r = run(
            Encryption::Implicit,
            Script::Normal { smtputf8: false },
            "127.0.0.1",
            &["localhost"],
            true,
            "rcpt@example.net",
            5,
        )
        .await;
        assert!(r.result.is_err());
        assert!(
            !r.log
                .commands
                .iter()
                .any(|(c, _)| c.starts_with("AUTH") || c.starts_with("MAIL"))
        );
    }

    #[tokio::test]
    async fn p07_every_refusal_stage_is_secret_free() {
        for stage in ["EHLO", "AUTH", "MAIL", "RCPT", "DATA"] {
            for code in [421u16, 450, 535, 550, 554] {
                let r = run(
                    Encryption::Starttls,
                    Script::Refuse { stage, code },
                    "localhost",
                    &["localhost"],
                    true,
                    "rcpt@example.net",
                    5,
                )
                .await;
                let e = r.result.unwrap_err();
                assert_secret_free(&e);
            }
        }
        // connect refused
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let settings = EmailSettings {
            transport: Some(Transport::Smtp),
            from: "sender@example.com".to_owned(),
            smtp: Some(SmtpSettings {
                host: "localhost".into(),
                port,
                tls: Encryption::Implicit,
                username: None,
                password: None,
                ca_pem: None,
                timeout_seconds: 2,
            }),
        };
        let e = settings
            .build(None)
            .unwrap()
            .send(&Message {
                to: "rcpt@example.net".into(),
                subject: "s".into(),
                body: BODY.into(),
            })
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("SMTP connection or protocol failure"));
        assert_secret_free(&e);
    }

    /// The relay accepted the message (250 after DATA) but stalls on QUIT. Is it reported as a failure?
    #[tokio::test]
    async fn p08_accepted_message_then_quit_stall_is_success() {
        let r = run(
            Encryption::Starttls,
            Script::StallOnQuit,
            "localhost",
            &["localhost"],
            true,
            "rcpt@example.net",
            2,
        )
        .await;
        assert!(r.log.data_accepted, "the relay accepted the message");
        assert!(r.result.is_ok(), "DATA acceptance is delivery success");
        assert!(r.elapsed < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn p09_slow_drip_is_bounded_by_the_outer_deadline() {
        let r = run(
            Encryption::None,
            Script::SlowDrip,
            "localhost",
            &["localhost"],
            false,
            "rcpt@example.net",
            2,
        )
        .await;
        assert!(r.result.unwrap_err().contains("timed out"));
        assert!(r.elapsed < Duration::from_secs(4));
    }
    #[tokio::test]
    async fn data_reply_stall_still_fails_within_the_deadline() {
        let r = run(
            Encryption::Starttls,
            Script::StallBeforeDataReply,
            "localhost",
            &["localhost"],
            true,
            "rcpt@example.net",
            1,
        )
        .await;
        assert!(r.result.unwrap_err().contains("SMTP delivery timed out"));
        assert!(!r.log.data_accepted);
        assert!(r.elapsed < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn idn_domains_work_without_smtputf8_but_unicode_local_parts_need_it() {
        let r = run(
            Encryption::Starttls,
            Script::Normal { smtputf8: false },
            "localhost",
            &["localhost"],
            true,
            "user@bücher.example",
            2,
        )
        .await;
        assert!(r.result.is_ok());
        assert!(
            r.log
                .commands
                .iter()
                .any(|(c, _)| c == "RCPT TO:<user@xn--bcher-kva.example>\r\n")
        );
        assert!(r.log.data.contains("To: user@xn--bcher-kva.example"));
        let r = run(
            Encryption::Starttls,
            Script::Normal { smtputf8: false },
            "localhost",
            &["localhost"],
            true,
            "ünï@example.com",
            2,
        )
        .await;
        assert!(
            r.result
                .unwrap_err()
                .contains("SMTP relay does not support SMTPUTF8 for Unicode local parts")
        );
        assert!(
            !r.log
                .commands
                .iter()
                .any(|(c, _)| c.starts_with("AUTH") || c.starts_with("MAIL"))
        );
        let r = run(
            Encryption::Starttls,
            Script::Normal { smtputf8: true },
            "localhost",
            &["localhost"],
            true,
            "ünï@example.com",
            2,
        )
        .await;
        assert!(r.result.is_ok());
        assert!(
            r.log
                .commands
                .iter()
                .any(|(c, _)| c.starts_with("MAIL FROM:") && c.contains("SMTPUTF8"))
        );
    }
}

#[derive(Deserialize)]
struct MailConfig {
    auth: MailAuth,
}
#[derive(Deserialize)]
struct MailAuth {
    email: EmailSettings,
}

fn loaded_email(port: u16, tls: Encryption, pem: &str) -> EmailSettings {
    let directory = tempfile::tempdir().unwrap();
    let password = directory.path().join("password");
    let ca = directory.path().join("ca");
    std::fs::write(&password, format!("{PASSWORD}\r\n")).unwrap();
    std::fs::write(&ca, pem).unwrap();
    let mut environment = vec![
        ("APP__AUTH__EMAIL__TRANSPORT".to_owned(), "smtp".to_owned()),
        (
            "APP__AUTH__EMAIL__FROM".to_owned(),
            "Example <sender@example.com>".to_owned(),
        ),
        (
            "APP__AUTH__EMAIL__SMTP__HOST".to_owned(),
            "localhost".to_owned(),
        ),
        ("APP__AUTH__EMAIL__SMTP__PORT".to_owned(), port.to_string()),
        (
            "APP__AUTH__EMAIL__SMTP__TLS".to_owned(),
            match tls {
                Encryption::Starttls => "starttls",
                Encryption::Implicit => "implicit",
                Encryption::None => "none",
            }
            .to_owned(),
        ),
        (
            "APP__AUTH__EMAIL__SMTP__TIMEOUT_SECONDS".to_owned(),
            "1".to_owned(),
        ),
        (
            "APP__AUTH__EMAIL__SMTP__USERNAME".to_owned(),
            "smtp-user".to_owned(),
        ),
        (
            "APP__AUTH__EMAIL__SMTP__PASSWORD_FILE".to_owned(),
            password.to_string_lossy().into_owned(),
        ),
    ];
    if tls != Encryption::None {
        environment.push((
            "APP__AUTH__EMAIL__SMTP__CA_PEM_FILE".to_owned(),
            ca.to_string_lossy().into_owned(),
        ));
    }
    let config: MailConfig =
        ::settings::load_from_env(directory.path(), "smtp", "test", environment).unwrap();
    assert!(!format!("{:?}", config.auth.email).contains(PASSWORD));
    assert!(
        !config
            .auth
            .email
            .smtp
            .as_ref()
            .unwrap()
            .password
            .as_ref()
            .unwrap()
            .to_string()
            .contains(PASSWORD)
    );
    // Dropping the directory removes both files. Sending must use the once-loaded contents.
    config.auth.email
}

fn refused(settings: &EmailSettings, wording: &str) {
    let error = settings
        .build(Some("test"))
        .err()
        .expect("configuration must be refused")
        .to_string();
    assert!(error.contains(wording), "{error}");
    assert!(!error.contains(PASSWORD));
}

#[test]
fn remaining_configuration_refusals_name_the_operator_contract() {
    refused(
        &EmailSettings {
            transport: Some(Transport::Smtp),
            ..Default::default()
        },
        "smtp settings are missing",
    );
    refused(
        &EmailSettings {
            transport: Some(Transport::Log),
            from: "sender@example.com".to_owned(),
            smtp: None,
        },
        "log transport does not accept from or smtp",
    );
    let mut settings = config(25, Encryption::None);
    settings.smtp.as_mut().unwrap().ca_pem = Some("public certificate".to_owned());
    refused(&settings, "smtp.ca_pem requires TLS");
    let mut settings = config(465, Encryption::Implicit);
    settings.smtp.as_mut().unwrap().username = Some("user".to_owned());
    refused(
        &settings,
        "smtp.username and smtp.password must be configured together",
    );
    settings.smtp.as_mut().unwrap().username = None;
    settings.smtp.as_mut().unwrap().password = Some(Password::new(PASSWORD.to_owned()));
    refused(
        &settings,
        "smtp.username and smtp.password must be configured together",
    );
    settings.smtp.as_mut().unwrap().username = Some(String::new());
    refused(
        &settings,
        "smtp.username and smtp.password must be configured together",
    );
    settings.smtp.as_mut().unwrap().username = Some("user".to_owned());
    settings.smtp.as_mut().unwrap().password = Some(Password::new(String::new()));
    refused(&settings, "smtp.password is empty");
    settings.smtp.as_mut().unwrap().password = Some(Password::new("x".repeat(16 * 1024 + 1)));
    refused(&settings, "smtp.password exceeds the 16 KiB limit");
    let mut settings = config(465, Encryption::Implicit);
    settings.smtp.as_mut().unwrap().ca_pem =
        Some("-----BEGIN CERTIFICATE-----\nnot base64\n-----END CERTIFICATE-----".to_owned());
    refused(&settings, "invalid smtp.ca_pem PEM");
    settings.smtp.as_mut().unwrap().ca_pem = Some("x".repeat(::settings::MAX_FILE_BYTES + 1));
    refused(&settings, "smtp.ca_pem exceeds the 1 MiB limit");
    for host in [
        "smtp example.com",
        "smtp.example.com:587",
        "smtp.example.com/path",
        "::1",
        "[::1]:587",
    ] {
        let mut settings = config(465, Encryption::Implicit);
        settings.smtp.as_mut().unwrap().host = host.to_owned();
        refused(&settings, "smtp.host must be a hostname or IP literal");
    }
    for host in ["smtp.example.com", "192.0.2.1", "[2001:db8::1]"] {
        let mut settings = config(25, Encryption::None);
        settings.smtp.as_mut().unwrap().host = host.to_owned();
        refused(&settings, "smtp.tls = none requires a loopback smtp.host");
    }
    for host in ["localhost", "127.0.0.2", "[::1]"] {
        let mut settings = config(25, Encryption::None);
        settings.smtp.as_mut().unwrap().host = host.to_owned();
        assert!(settings.build(Some("test")).is_ok());
    }
    let error = serde_json::from_value::<EmailSettings>(serde_json::json!({
        "transport": "smtp", "smtp": {"host": "localhost", "port": 465, "tls": "opportunistic"}
    }))
    .unwrap_err()
    .to_string();
    assert!(error.contains("unknown variant"));
    assert!(error.contains("opportunistic"));
}

#[test]
fn unicode_relay_hosts_require_an_explicit_ascii_idna_spelling() {
    let mut settings = config(465, Encryption::Implicit);
    settings.smtp.as_mut().unwrap().host = "smtp.bücher.example".to_owned();
    refused(
        &settings,
        "smtp.host must be ASCII; configure its IDNA/punycode hostname",
    );
    settings.smtp.as_mut().unwrap().host = "smtp.xn--bcher-kva.example".to_owned();
    assert!(settings.build(None).is_ok());
}

#[tokio::test]
async fn a_non_crlf_invalid_recipient_is_classified_before_connecting() {
    let mailer = config(1, Encryption::None).build(Some("test")).unwrap();
    let mut message = message();
    message.to = "not-a-mailbox".to_owned();
    assert!(
        mailer
            .send(&message)
            .await
            .unwrap_err()
            .to_string()
            .contains("invalid recipient mailbox")
    );
}

#[test]
fn password_file_errors_are_refused_by_the_shared_loader() {
    let directory = tempfile::tempdir().unwrap();
    let error = ::settings::load_from_env::<MailConfig>(
        directory.path(),
        "smtp",
        "test",
        [(
            "APP__AUTH__EMAIL__SMTP__PASSWORD_FILE".to_owned(),
            directory
                .path()
                .join("absent")
                .to_string_lossy()
                .into_owned(),
        )],
    )
    .err()
    .expect("missing password must fail")
    .to_string();
    assert!(error.contains("could not read APP__AUTH__EMAIL__SMTP__PASSWORD_FILE"));
    let error = ::settings::load_from_env::<MailConfig>(
        directory.path(),
        "smtp",
        "test",
        [(
            "APP__AUTH__EMAIL__SMTP__CA_PEM_FILE".to_owned(),
            directory
                .path()
                .join("absent")
                .to_string_lossy()
                .into_owned(),
        )],
    )
    .err()
    .expect("missing CA must fail")
    .to_string();
    assert!(error.contains("could not read APP__AUTH__EMAIL__SMTP__CA_PEM_FILE"));
}
