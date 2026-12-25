//! Desktop, e-mail and webhook notifications, plus the activity log.
use crate::util::*;
use anyhow::{Context, Result};
use lettre::message::Mailbox;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{Message, SmtpTransport, Transport};
use serde::{Deserialize, Serialize};
use std::io::Write;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub desktop: bool,
    pub only_failures: bool,
    pub smtp_host: String,
    /// 0 selects the default of the security mode.
    pub smtp_port: u16,
    /// "tls", "starttls" or "none".
    pub smtp_security: String,
    pub smtp_user: String,
    pub smtp_password: String,
    pub mail_from: String,
    pub mail_to: String,
    /// Receives a JSON POST; works with ntfy, Slack-compatible and self-made endpoints.
    pub webhook: String,
}

impl Settings {
    pub fn load() -> Settings {
        std::fs::read(config_dir().join("settings.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }
    pub fn save(&self) -> Result<()> {
        private_dir(&config_dir())?;
        write_atomic(&config_dir().join("settings.json"), &serde_json::to_vec_pretty(self)?)
    }
}

/// Sends through every configured channel; returns the problems.
pub fn send(s: &Settings, ok: bool, title: &str, body: &str) -> Vec<String> {
    let mut errs = Vec::new();
    if ok && s.only_failures {
        return errs;
    }
    if s.desktop {
        if let Err(e) = desktop(ok, title, body) {
            errs.push(format!("desktop: {e:#}"));
        }
    }
    if !s.smtp_host.is_empty() && !s.mail_to.is_empty() {
        if let Err(e) = mail(s, title, body) {
            errs.push(format!("e-mail: {e:#}"));
        }
    }
    if !s.webhook.is_empty() {
        let r = ureq::AgentBuilder::new()
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .post(&s.webhook)
            .set("Content-Type", "application/json")
            .send_string(&serde_json::json!({ "ok": ok, "title": title, "text": body }).to_string());
        if let Err(e) = r {
            // The error text would repeat the URL, which may hold a token.
            errs.push(format!("webhook: {}", if let ureq::Error::Status(c, _) = e { format!("HTTP {c}") } else { "connection failed".into() }));
        }
    }
    errs
}

fn desktop(ok: bool, title: &str, body: &str) -> Result<()> {
    let icon = if ok { "emblem-ok-symbolic" } else { "dialog-warning-symbolic" };
    if !is_root() {
        return run("notify-send", &["-a", "Sectora", "-i", icon, "--", title, body]).map(|_| ());
    }
    // A system job has no session: hand over to every logged-in user's bus.
    let mut failed = None;
    for e in std::fs::read_dir("/run/user").into_iter().flatten().flatten() {
        let uid = e.file_name().to_string_lossy().into_owned();
        let bus = e.path().join("bus");
        if uid == "0" || !bus.exists() {
            continue;
        }
        let addr = format!("DBUS_SESSION_BUS_ADDRESS=unix:path={}", bus.display());
        let r = run("setpriv", &["--reuid", &uid, "--clear-groups", "env", &addr, "notify-send", "-a", "Sectora", "-i", icon, "--", title, body]);
        failed = failed.or(r.err());
    }
    failed.map_or(Ok(()), Err)
}

fn mail(s: &Settings, title: &str, body: &str) -> Result<()> {
    let from = if s.mail_from.is_empty() { s.mail_to.split(',').next().unwrap_or("").trim() } else { &s.mail_from };
    let mut m = Message::builder().from(from.parse::<Mailbox>().context("sender address")?).subject(title);
    for to in s.mail_to.split(',') {
        m = m.to(to.trim().parse::<Mailbox>().context("recipient address")?);
    }
    let mut t = match s.smtp_security.as_str() {
        "none" => SmtpTransport::builder_dangerous(&s.smtp_host),
        "starttls" => SmtpTransport::starttls_relay(&s.smtp_host)?,
        _ => SmtpTransport::relay(&s.smtp_host)?,
    };
    if s.smtp_port != 0 {
        t = t.port(s.smtp_port);
    }
    if !s.smtp_user.is_empty() {
        t = t.credentials(Credentials::new(s.smtp_user.clone(), s.smtp_password.clone()));
    }
    t.timeout(Some(std::time::Duration::from_secs(30))).build().send(&m.body(body.to_string())?)?;
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Activity {
    pub time: chrono::DateTime<chrono::Utc>,
    pub action: String,
    pub job: String,
    pub ok: bool,
    pub text: String,
}
fn log_path() -> std::path::PathBuf {
    state_dir().join("activity.jsonl")
}
pub fn record(action: &str, job: &str, ok: bool, text: &str) {
    let a = Activity { time: chrono::Utc::now(), action: action.into(), job: job.into(), ok, text: text.into() };
    let _ = (|| -> Result<()> {
        private_dir(&state_dir())?;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(log_path())?;
        f.write_all(format!("{}\n", serde_json::to_string(&a)?).as_bytes())?;
        Ok(())
    })();
}
/// Newest first.
pub fn activity(limit: usize) -> Vec<Activity> {
    let t = std::fs::read_to_string(log_path()).unwrap_or_default();
    t.lines().rev().filter_map(|l| serde_json::from_str(l).ok()).take(limit).collect()
}
