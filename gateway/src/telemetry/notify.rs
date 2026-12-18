//! Reporting and media never wait on network delivery or local mail services.
use reqwest::{Client, Url, redirect::Policy};
use std::{env, io, process::Stdio, time::Duration};
use tokio::{io::AsyncWriteExt, process::Command, sync::mpsc, task::JoinHandle};

pub(super) struct Notifier {
    webhook: Option<(Client, Url)>,
    email: Option<String>,
    syslog: bool,
}

impl Notifier {
    pub fn load() -> io::Result<Self> {
        let webhook = if let Ok(url) = env::var("RTP_ALERT_WEBHOOK") {
            let url = Url::parse(&url)
                .ok()
                .filter(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some())
                .ok_or_else(|| io::Error::other("invalid RTP_ALERT_WEBHOOK"))?;
            let client = Client::builder()
                .timeout(Duration::from_secs(3))
                .redirect(Policy::none())
                .build()
                .map_err(io::Error::other)?;
            Some((client, url))
        } else {
            None
        };
        let email = env::var("RTP_ALERT_EMAIL").ok();
        if email.as_ref().is_some_and(|email| {
            !email.contains('@')
                || email.starts_with('-')
                || email.chars().any(|c| c.is_control() || c.is_whitespace())
        }) {
            return Err(io::Error::other("invalid RTP_ALERT_EMAIL"));
        }
        let syslog = super::setting("RTP_ALERT_SYSLOG", false, false..=true)?;
        Ok(Self {
            webhook,
            email,
            syslog,
        })
    }

    pub fn start(self) -> (mpsc::Sender<String>, JoinHandle<()>) {
        let (tx, mut rx) = mpsc::channel::<String>(128);
        let task = tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                if let Some((client, url)) = &self.webhook {
                    let response = client
                        .post(url.clone())
                        .header("content-type", "application/json")
                        .body(message.clone())
                        .send()
                        .await;
                    // Do not include a webhook URL or API key in diagnostics.
                    if !response.is_ok_and(|r| r.status().is_success()) {
                        eprintln!("RTP quality webhook failed");
                    }
                }
                if self.syslog {
                    deliver(
                        "logger",
                        &["-p", "user.warning", "-t", "rtp-bridge"],
                        &message,
                    )
                    .await;
                }
                if let Some(email) = &self.email {
                    let mail = format!(
                        "To: {email}\nSubject: RTP media quality alert\nContent-Type: text/plain; charset=utf-8\n\n{message}\n"
                    );
                    deliver("sendmail", &["-i", "-t"], &mail).await;
                }
            }
        });
        (tx, task)
    }
}

async fn deliver(name: &str, args: &[&str], data: &str) {
    let send = async {
        let mut child = Command::new(name)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(data.as_bytes())
            .await?;
        child.wait().await
    };
    if !matches!(tokio::time::timeout(Duration::from_secs(3), send).await, Ok(Ok(status)) if status.success())
    {
        eprintln!("RTP quality alert delivery via {name} failed");
    }
}
