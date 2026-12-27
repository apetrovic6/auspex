//! Configured SMTP delivery. Network and relay errors are deliberately never formatted.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use lettre::message::{Mailbox, SinglePart};
use lettre::transport::smtp::authentication::{Credentials, Mechanism};
use lettre::transport::smtp::client::{AsyncSmtpConnection, Certificate, Tls, TlsParameters};
use lettre::transport::smtp::extension::{ClientId, Extension};
use serde::Deserialize;

use super::{LogMailer, MailError, Mailer, Message};

/// `[auth.email]`. Absence is not permission to log credentials.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EmailSettings {
    pub transport: Option<Transport>,
    pub from: String,
    pub smtp: Option<SmtpSettings>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Log,
    Smtp,
}

/// SMTP credentials and optional public CA arrive through settings' `_FILE` indirection.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmtpSettings {
    pub host: String,
    pub port: u16,
    pub tls: Encryption,
    pub username: Option<String>,
    pub password: Option<Password>,
    /// PEM contents, not a path. `CA_PEM_FILE` supports systemd `LoadCredential` / `DynamicUser`.
    pub ca_pem: Option<String>,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
}

/// A secret supplied through `APP__AUTH__EMAIL__SMTP__PASSWORD_FILE`, never committed TOML.
#[derive(Clone, Deserialize)]
#[serde(transparent)]
pub struct Password(String);

impl Password {
    #[must_use]
    pub const fn new(value: String) -> Self {
        Self(value)
    }
}

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password([REDACTED])")
    }
}

impl fmt::Display for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Encryption {
    Starttls,
    Implicit,
    None,
}

const fn default_timeout() -> u64 {
    30
}

fn invalid(message: &str) -> ::settings::Error {
    ::settings::Error::Invalid(format!("auth.email: {message}"))
}

fn header_safe(value: &str) -> bool {
    !value.contains(['\r', '\n'])
}

fn mailbox(value: &str) -> Result<Mailbox, ()> {
    let mut mailbox: Mailbox = value.parse().map_err(|_| ())?;
    let domain = idna::domain_to_ascii(mailbox.email.domain()).map_err(|_| ())?;
    mailbox.email = lettre::Address::new(mailbox.email.user(), domain).map_err(|_| ())?;
    Ok(mailbox)
}

fn loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn relay_host(host: &str) -> Result<&str, ::settings::Error> {
    if !host.is_ascii() {
        return Err(invalid(
            "smtp.host must be ASCII; configure its IDNA/punycode hostname",
        ));
    }
    let bracketed = host.strip_prefix('[').and_then(|h| h.strip_suffix(']'));
    let bracketed_ipv6 = bracketed.is_some_and(|h| h.parse::<std::net::Ipv6Addr>().is_ok());
    if host.is_empty()
        || host.chars().any(char::is_whitespace)
        || host.contains('/')
        || (host.contains(':') && !bracketed_ipv6)
        || (host.contains(['[', ']']) && !bracketed_ipv6)
    {
        return Err(invalid(
            "smtp.host must be a hostname or IP literal, without a port, path or whitespace",
        ));
    }
    Ok(if bracketed_ipv6 {
        bracketed.unwrap_or_default()
    } else {
        host
    })
}

impl EmailSettings {
    /// Validate files, TLS and the raw profile before opening a socket.
    ///
    /// # Errors
    /// Refuses missing or unsafe transport settings; errors never include file contents.
    pub fn validate(&self, profile: Option<&str>) -> Result<(), ::settings::Error> {
        self.build(profile).map(|_| ())
    }

    /// Build a transport without connecting to the relay.
    ///
    /// # Errors
    /// Invalid configuration, inaccessible password/CA or unsafe development transport.
    pub fn build(&self, profile: Option<&str>) -> Result<ConfiguredMailer, ::settings::Error> {
        match self.transport {
            None => Err(invalid(
                "transport is unset — configure [auth.email] transport = smtp (or log explicitly for local/test)",
            )),
            Some(Transport::Log) => {
                if self.smtp.is_some() || !self.from.is_empty() {
                    return Err(invalid(
                        "log transport does not accept from or smtp settings",
                    ));
                }
                Ok(ConfiguredMailer::Log(LogMailer::for_profile(profile)?))
            }
            Some(Transport::Smtp) => self.build_smtp(profile).map(ConfiguredMailer::Smtp),
        }
    }

    fn build_smtp(&self, profile: Option<&str>) -> Result<SmtpMailer, ::settings::Error> {
        let smtp = self
            .smtp
            .as_ref()
            .ok_or_else(|| invalid("smtp settings are missing"))?;
        let host = relay_host(&smtp.host)?;
        if smtp.port == 0 {
            return Err(invalid("smtp.port must be 1..=65535"));
        }
        if !(1..=300).contains(&smtp.timeout_seconds) {
            return Err(invalid("smtp.timeout_seconds must be 1..=300"));
        }
        if smtp.tls == Encryption::None
            && !profile.is_some_and(|p| super::LOG_MAILER_PROFILES.contains(&p))
        {
            return Err(invalid(
                "smtp.tls = none requires APP_PROFILE explicitly local or test",
            ));
        }
        if smtp.tls == Encryption::None && !loopback(host) {
            return Err(invalid("smtp.tls = none requires a loopback smtp.host"));
        }
        if !header_safe(&self.from) {
            return Err(invalid("from must be a valid mailbox without CR/LF"));
        }
        let from = mailbox(&self.from).map_err(|()| invalid("from must be a valid mailbox"))?;
        let tls = if smtp.tls == Encryption::None {
            if smtp.ca_pem.is_some() {
                return Err(invalid("smtp.ca_pem requires TLS"));
            }
            Tls::None
        } else {
            let mut parameters = TlsParameters::builder(host.to_owned());
            if let Some(pem) = &smtp.ca_pem {
                if pem.len() > ::settings::MAX_FILE_BYTES {
                    return Err(invalid("smtp.ca_pem exceeds the 1 MiB limit"));
                }
                // lettre accepts an empty PEM iterator; require a certificate here.
                if !pem.contains("-----BEGIN CERTIFICATE-----") {
                    return Err(invalid("smtp.ca_pem must contain a PEM certificate"));
                }
                let certificate = Certificate::from_pem(pem.as_bytes())
                    .map_err(|_| invalid("invalid smtp.ca_pem PEM"))?;
                parameters = parameters.add_root_certificate(certificate);
            }
            let parameters = parameters
                .build_rustls()
                .map_err(|_| invalid("invalid SMTP TLS configuration"))?;
            match smtp.tls {
                Encryption::Starttls => Tls::Required(parameters),
                Encryption::Implicit => Tls::Wrapper(parameters),
                Encryption::None => unreachable!(),
            }
        };
        let timeout = Duration::from_secs(smtp.timeout_seconds);
        let credentials = match (&smtp.username, &smtp.password) {
            (None, None) => None,
            (Some(username), Some(password)) if !username.is_empty() => {
                let password = &password.0;
                if password.is_empty() {
                    return Err(invalid("smtp.password is empty"));
                }
                if password.len() > 16 * 1024 {
                    return Err(invalid("smtp.password exceeds the 16 KiB limit"));
                }
                Some(Credentials::new(username.clone(), password.clone()))
            }
            _ => {
                return Err(invalid(
                    "smtp.username and smtp.password must be configured together",
                ));
            }
        };
        Ok(SmtpMailer {
            host: host.to_owned(),
            port: smtp.port,
            tls,
            credentials,
            hello_name: ClientId::Domain(from.email.domain().to_owned()),
            from,
            timeout,
        })
    }
}

/// Selected once at startup; the Mailer trait stays open to other transports.
// Selected once, not stored in a collection: boxing only adds an allocation and indirection.
#[expect(clippy::large_enum_variant)]
pub enum ConfiguredMailer {
    Log(LogMailer),
    Smtp(SmtpMailer),
}

impl Mailer for ConfiguredMailer {
    async fn send(&self, message: &Message) -> Result<(), MailError> {
        match self {
            Self::Log(mailer) => mailer.send(message).await,
            Self::Smtp(mailer) => mailer.send(message).await,
        }
    }
}

/// One connection per message, no stale authenticated pool or background maintenance task.
pub struct SmtpMailer {
    host: String,
    port: u16,
    tls: Tls,
    credentials: Option<Credentials>,
    hello_name: ClientId,
    from: Mailbox,
    timeout: Duration,
}

impl Mailer for SmtpMailer {
    async fn send(&self, message: &Message) -> Result<(), MailError> {
        if !header_safe(&message.to) || !header_safe(&message.subject) {
            return Err(MailError::permanent("invalid message headers").undelivered());
        }
        let to = mailbox(&message.to)
            .map_err(|()| MailError::permanent("invalid recipient mailbox").undelivered())?;
        let mail = lettre::Message::builder()
            .from(self.from.clone())
            .to(to)
            .subject(&message.subject)
            .date_now()
            .message_id(Some(format!(
                "<{}@{}>",
                uuid::Uuid::new_v4(),
                self.from.email.domain()
            )))
            .singlepart(SinglePart::plain(message.body.clone()))
            .map_err(|_| MailError::permanent("invalid message").undelivered())?;
        // Set when the message starts to be handed over (MAIL FROM onwards). Before that, every
        // failure is known to precede delivery; after it, a timeout may follow a relay that
        // already has the message, so a timeout stays ambiguous.
        let handing_over = AtomicBool::new(false);
        // The deadline ends at DATA acceptance. QUIT cannot revoke an already delivered link.
        let mut connection = tokio::time::timeout(self.timeout, self.deliver(&mail, &handing_over))
            .await
            .map_err(|_| {
                let error = MailError::transient("SMTP delivery timed out");
                if handing_over.load(Ordering::Relaxed) {
                    error
                } else {
                    error.undelivered()
                }
            })??;
        let _ = tokio::time::timeout(Duration::from_millis(250), connection.quit()).await;
        Ok(())
    }
}

impl SmtpMailer {
    /// Connect, secure, authenticate and send. A failure before `send` (the connection, TLS,
    /// AUTH, a missing extension) is marked undelivered. Inside lettre's `send`, a **reply** that
    /// refuses (4xx or 5xx, at MAIL, RCPT, DATA or after the message) is marked undelivered too:
    /// RFC 5321 says the relay did not take the message, and lettre builds its `Transient` and
    /// `Permanent` kinds only from such a complete reply. Anything else there (a hang-up, an
    /// incomplete or unexpected reply, a network or TLS error) stays ambiguous: the relay may
    /// have the message, so the sender keeps the link counted (RT-96).
    async fn deliver(
        &self,
        mail: &lettre::Message,
        handing_over: &AtomicBool,
    ) -> Result<AsyncSmtpConnection, MailError> {
        // lettre's timeout only bounds TCP connect; the caller bounds DNS, TLS and commands.
        let wrapper = match &self.tls {
            Tls::Wrapper(parameters) => Some(parameters.clone()),
            _ => None,
        };
        let mut connection = AsyncSmtpConnection::connect_tokio1(
            (self.host.as_str(), self.port),
            Some(self.timeout),
            &self.hello_name,
            wrapper,
            None,
        )
        .await
        .map_err(|error| smtp_error(&error).undelivered())?;
        match &self.tls {
            Tls::Required(parameters) => {
                connection
                    .starttls(parameters.clone(), &self.hello_name)
                    .await
                    .map_err(|error| smtp_error(&error).undelivered())?;
            }
            Tls::Opportunistic(parameters) if connection.can_starttls() => {
                connection
                    .starttls(parameters.clone(), &self.hello_name)
                    .await
                    .map_err(|error| smtp_error(&error).undelivered())?;
            }
            _ => {}
        }
        let needs_smtp_utf8 = mail
            .envelope()
            .from()
            .is_some_and(|address| !address.user().is_ascii())
            || mail
                .envelope()
                .to()
                .iter()
                .any(|address| !address.user().is_ascii());
        if needs_smtp_utf8
            && !connection
                .server_info()
                .supports_feature(Extension::SmtpUtfEight)
        {
            return Err(MailError::permanent(
                "SMTP relay does not support SMTPUTF8 for Unicode local parts",
            )
            .undelivered());
        }
        if let Some(credentials) = &self.credentials {
            connection
                .auth(&[Mechanism::Plain, Mechanism::Login], credentials)
                .await
                .map_err(|error| smtp_error(&error).undelivered())?;
        }
        handing_over.store(true, Ordering::Relaxed);
        connection
            .send(mail.envelope(), &mail.formatted())
            .await
            .map_err(|error| {
                let refused = error.is_transient() || error.is_permanent();
                let mapped = smtp_error(&error);
                if refused {
                    mapped.undelivered()
                } else {
                    mapped
                }
            })?;
        Ok(connection)
    }
}

fn smtp_error(error: &lettre::transport::smtp::Error) -> MailError {
    // A 5xx is the relay refusing this message for good. A 4xx, a timeout, a TLS or a connection
    // failure may not repeat; lettre's third class (protocol) is a connection-level failure too.
    if error.is_permanent() {
        MailError::permanent("SMTP permanent refusal")
    } else if error.is_transient() {
        MailError::transient("SMTP transient refusal")
    } else {
        MailError::transient("SMTP connection or protocol failure")
    }
}

#[cfg(test)]
mod tests;
