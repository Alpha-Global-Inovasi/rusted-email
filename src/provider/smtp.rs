use super::EmailProvider;
use crate::config::SmtpConfig;
use crate::dto::request::{EmailContent, EmailRequest};
use crate::error::EmailError;
use crate::text::html_to_text;
use async_trait::async_trait;
use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
    message::{Attachment, MultiPart, SinglePart, header::ContentType},
    transport::smtp::authentication::{Credentials, Mechanism},
};

pub struct SmtpProvider {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from_email: String,
    from_name: String,
}

impl SmtpProvider {
    pub fn new(
        config: SmtpConfig,
        from_email: String,
        from_name: String,
    ) -> Result<Self, EmailError> {
        let mut transport_builder = if config.use_tls && config.port == 465 {
            // Implicit TLS (SMTPS): TLS from the first byte, no STARTTLS (port 465)
            AsyncSmtpTransport::<Tokio1Executor>::relay(&config.host)
                .map_err(|e| EmailError::ConfigError(e.to_string()))?
                .port(config.port)
        } else if config.use_tls {
            // STARTTLS: connect plain, then upgrade to TLS (port 587)
            AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&config.host)
                .map_err(|e| EmailError::ConfigError(e.to_string()))?
                .port(config.port)
        } else {
            // No TLS: plain text connection
            AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&config.host).port(config.port)
        };

        // Servers without AUTH (Mailpit, a local relay) reject a client that insists on
        // logging in, so only send credentials when a username is configured.
        if !config.username.is_empty() {
            transport_builder = transport_builder
                .credentials(Credentials::new(config.username, config.password))
                .authentication(vec![Mechanism::Login, Mechanism::Plain]);
        }

        let transport = transport_builder.build();

        Ok(Self {
            transport,
            from_email,
            from_name,
        })
    }
}

fn build_message(from: &str, req: EmailRequest) -> Result<Message, EmailError> {
    let mut builder = Message::builder()
        .from(
            from.parse()
                .map_err(|e| EmailError::BuildError(format!("Invalid from address: {}", e)))?,
        )
        .subject(req.subject);

    for to in req.to {
        builder = builder.to(to
            .parse()
            .map_err(|e| EmailError::BuildError(format!("Invalid to address: {}", e)))?);
    }

    for cc in req.cc {
        builder = builder.cc(cc
            .parse()
            .map_err(|e| EmailError::BuildError(format!("Invalid cc address: {}", e)))?);
    }

    for bcc in req.bcc {
        builder = builder.bcc(
            bcc.parse()
                .map_err(|e| EmailError::BuildError(format!("Invalid bcc address: {}", e)))?,
        );
    }

    let html_body = |html: String, text: Option<String>| {
        let text = text.unwrap_or_else(|| html_to_text(&html));
        MultiPart::alternative()
            .singlepart(
                SinglePart::builder()
                    .header(ContentType::TEXT_PLAIN)
                    .body(text),
            )
            .singlepart(
                SinglePart::builder()
                    .header(ContentType::TEXT_HTML)
                    .body(html),
            )
    };

    let result = if req.attachments.is_empty() {
        match req.content {
            EmailContent::Plain(text) => builder.body(text),
            EmailContent::Html(html) => builder.multipart(html_body(html, None)),
            EmailContent::Alternative { html, text } => {
                builder.multipart(html_body(html, Some(text)))
            }
            // Template should be rendered BEFORE calling provider.send
            EmailContent::Template { .. } => {
                return Err(EmailError::ProviderError(
                    "Template content should be rendered before sending".to_string(),
                ));
            }
        }
    } else {
        let mut mixed = match req.content {
            EmailContent::Plain(text) => MultiPart::mixed().singlepart(SinglePart::plain(text)),
            EmailContent::Html(html) => MultiPart::mixed().multipart(html_body(html, None)),
            EmailContent::Alternative { html, text } => {
                MultiPart::mixed().multipart(html_body(html, Some(text)))
            }
            // Template should be rendered BEFORE calling provider.send
            EmailContent::Template { .. } => {
                return Err(EmailError::ProviderError(
                    "Template content should be rendered before sending".to_string(),
                ));
            }
        };

        for attachment in req.attachments {
            let content_type = ContentType::parse(&attachment.content_type)
                .map_err(|e| EmailError::BuildError(format!("Invalid content type: {}", e)))?;
            mixed = mixed.singlepart(
                Attachment::new(attachment.filename).body(attachment.content, content_type),
            );
        }

        builder.multipart(mixed)
    };

    result.map_err(|e| EmailError::BuildError(e.to_string()))
}

#[async_trait]
impl EmailProvider for SmtpProvider {
    async fn send(&self, req: EmailRequest) -> Result<(), EmailError> {
        let from = format!("{} <{}>", self.from_name, self.from_email);
        let email = build_message(&from, req)?;

        self.transport
            .send(email)
            .await
            .map_err(|e| EmailError::SmtpError(e.to_string()))?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::request::EmailAttachment;

    fn request() -> crate::dto::request::EmailRequestBuilder {
        EmailRequest::builder()
            .to("to@example.com")
            .subject("Hello")
            .html("<p>Hello</p>")
    }

    fn build(req: EmailRequest) -> Message {
        build_message("Sender <from@example.com>", req).unwrap()
    }

    #[test]
    fn sends_to_cc_and_hides_bcc() {
        let message = build(
            request()
                .cc("cc@example.com")
                .bcc("bcc@example.com")
                .build()
                .unwrap(),
        );

        let recipients: Vec<String> = message
            .envelope()
            .to()
            .iter()
            .map(|a| a.to_string())
            .collect();
        assert!(recipients.contains(&"to@example.com".to_string()));
        assert!(recipients.contains(&"cc@example.com".to_string()));
        assert!(recipients.contains(&"bcc@example.com".to_string()));

        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(raw.contains("cc@example.com"));
        assert!(!raw.contains("bcc@example.com"));
    }

    #[test]
    fn includes_attachment_with_html_body() {
        let message = build(
            request()
                .attachment(EmailAttachment {
                    filename: "report.txt".to_string(),
                    content: b"attachment-content".to_vec(),
                    content_type: "text/plain".to_string(),
                })
                .build()
                .unwrap(),
        );

        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(raw.contains("multipart/mixed"));
        assert!(raw.contains("multipart/alternative"));
        assert!(raw.contains("report.txt"));
        assert!(raw.contains("attachment-content"));
        assert!(raw.contains("<p>Hello</p>"));
    }

    fn text_part(message: &Message) -> String {
        let raw = String::from_utf8(message.formatted()).unwrap();
        let start = raw
            .find("Content-Type: text/plain")
            .expect("text/plain part");
        let body = &raw[start..];
        let body = &body[body.find("\r\n\r\n").unwrap() + 4..];
        body[..body.find("\r\n--").unwrap()].to_string()
    }

    #[test]
    fn derives_the_text_part_from_html() {
        let message = build(
            EmailRequest::builder()
                .to("to@example.com")
                .subject("Reset")
                .html(r#"<p>Hi,</p><p><a href="https://app.example/r">Reset</a></p>"#)
                .build()
                .unwrap(),
        );
        let text = text_part(&message);
        assert!(text.contains("Reset (https://app.example/r)"), "{text}");
        assert!(!text.contains("modern client"));
    }

    #[test]
    fn keeps_a_given_text_part() {
        let message = build(
            EmailRequest::builder()
                .to("to@example.com")
                .subject("Hello")
                .html_with_text("<p>Hello</p>", "Hello in text")
                .build()
                .unwrap(),
        );
        assert_eq!(text_part(&message).trim(), "Hello in text");
    }

    #[test]
    fn rejects_invalid_attachment_content_type() {
        let req = request()
            .attachment(EmailAttachment {
                filename: "report.txt".to_string(),
                content: vec![1],
                content_type: "not a content type".to_string(),
            })
            .build()
            .unwrap();

        assert!(matches!(
            build_message("Sender <from@example.com>", req),
            Err(EmailError::BuildError(_))
        ));
    }

    #[test]
    fn rejects_unrendered_template() {
        let req = EmailRequest::builder()
            .to("to@example.com")
            .subject("Hello")
            .template("hello", serde_json::json!({}))
            .build()
            .unwrap();

        assert!(matches!(
            build_message("Sender <from@example.com>", req),
            Err(EmailError::ProviderError(_))
        ));
    }

    /// A one-connection SMTP server that, like Mailpit, does not advertise AUTH.
    async fn smtp_server_without_auth() -> u16 {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            write.write_all(b"220 localhost ESMTP\r\n").await.unwrap();
            let mut in_data = false;
            while let Ok(Some(line)) = lines.next_line().await {
                let reply: &[u8] = if in_data {
                    if line != "." {
                        continue;
                    }
                    in_data = false;
                    b"250 queued\r\n"
                } else {
                    match line.get(..4).map(str::to_ascii_uppercase).as_deref() {
                        Some("EHLO") => b"250-localhost\r\n250 8BITMIME\r\n",
                        Some("DATA") => {
                            in_data = true;
                            b"354 go ahead\r\n"
                        }
                        Some("QUIT") => b"221 bye\r\n",
                        _ => b"250 ok\r\n",
                    }
                };
                if write.write_all(reply).await.is_err() {
                    break;
                }
            }
        });
        port
    }

    fn plain_smtp(port: u16, username: &str) -> SmtpProvider {
        let config = SmtpConfig {
            host: "127.0.0.1".to_string(),
            port,
            username: username.to_string(),
            password: "secret".to_string(),
            use_tls: false,
        };
        SmtpProvider::new(config, "from@example.com".to_string(), "Sender".to_string()).unwrap()
    }

    #[tokio::test]
    async fn sends_without_auth_when_username_is_empty() {
        let port = smtp_server_without_auth().await;

        let result = plain_smtp(port, "").send(request().build().unwrap()).await;

        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn insists_on_auth_when_username_is_set() {
        let port = smtp_server_without_auth().await;

        let result = plain_smtp(port, "user")
            .send(request().build().unwrap())
            .await;

        assert!(
            matches!(result, Err(EmailError::SmtpError(_))),
            "{result:?}"
        );
    }
}
