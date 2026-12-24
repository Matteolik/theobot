use crate::{
    config::{Config, Mode, Policy},
    db::Db,
    docker::Engine,
    model::*,
};
use anyhow::{bail, Context, Result};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::time::{sleep, timeout};
use tracing::warn;

/// The handful of Bot API calls TheoBot needs, on the shared reqwest client.
/// (Replaces teloxide: 39 fewer crates, two unmaintained ones among them.)
pub struct BotApi {
    http: reqwest::Client,
    base: String,
}

#[derive(Deserialize)]
struct Reply<T> {
    ok: bool,
    result: Option<T>,
    #[serde(default)]
    description: String,
}

#[derive(Debug, Deserialize)]
pub struct Update {
    pub update_id: i64,
    pub message: Option<Message>,
    pub callback_query: Option<CallbackQuery>,
}
#[derive(Debug, Deserialize)]
pub struct Message {
    pub message_id: i64,
    pub chat: Chat,
    pub from: Option<User>,
    pub text: Option<String>,
}
#[derive(Debug, Deserialize)]
pub struct Chat {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
}
#[derive(Debug, Deserialize)]
pub struct User {
    pub id: u64,
}
#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    pub id: String,
    pub from: User,
    /// Also present (as an "inaccessible message") for old messages.
    pub message: Option<Message>,
    pub data: Option<String>,
}

impl BotApi {
    pub fn new(api_url: &str, token: &str) -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            base: format!("{}/bot{token}", api_url.trim_end_matches('/')),
        })
    }
    pub async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        body: Value,
        limit: Duration,
    ) -> Result<T> {
        let response = self
            .http
            .post(format!("{}/{method}", self.base))
            .json(&body)
            .timeout(limit)
            .send()
            .await
            // The URL contains the bot token: never let it reach an error/log.
            .map_err(|e| anyhow::anyhow!("{method}: {}", e.without_url()))?;
        let reply: Reply<T> = response
            .json()
            .await
            .map_err(|e| anyhow::anyhow!("{method}: invalid reply: {}", e.without_url()))?;
        if !reply.ok {
            bail!(
                "{method}: {}",
                reply.description.chars().take(200).collect::<String>()
            );
        }
        reply.result.context("Bot API reply without result")
    }
}

pub struct Telegram {
    pub cfg: Arc<Config>,
    pub db: Arc<Db>,
    pub engine: Arc<dyn Engine>,
    pub bot: BotApi,
    pub http: reqwest::Client,
    pub ready: Arc<ControlGate>,
}

fn private_owner(chat: &Chat, from: Option<u64>, cfg: &Config) -> bool {
    chat.kind == "private" && chat.id == cfg.chat_id && from == Some(cfg.user_id)
}
/// Accept "/status", "status", "/Status@bot" and the Italian aliases of the
/// Python bot. Returns "" for anything else.
pub fn command(word: &str) -> &'static str {
    let word = word.split('@').next().unwrap_or_default();
    match word
        .strip_prefix('/')
        .unwrap_or(word)
        .to_lowercase()
        .as_str()
    {
        "status" | "stato" => "status",
        "app" | "container" => "app",
        "aggiorna" => "aggiorna",
        "storico" => "storico",
        "help" | "start" | "aiuto" => "help",
        _ => "",
    }
}
fn shorten(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}
fn state_label(state: &str) -> &str {
    match state {
        "queued" => "In coda",
        "preparing" => "Preparazione",
        "pulling" => "Download",
        "applying" => "Aggiornamento",
        "verifying" => "Verifica",
        "rolling_back" => "Ripristino",
        "success" => "Aggiornato",
        "noop" => "Già aggiornato",
        "rolled_back" => "Ripristinato",
        "failed" => "Bloccato",
        "recovery_required" => "RICHIEDE INTERVENTO",
        _ => "Sconosciuto",
    }
}

impl Telegram {
    pub fn new(
        cfg: Arc<Config>,
        db: Arc<Db>,
        engine: Arc<dyn Engine>,
        ready: Arc<ControlGate>,
    ) -> Result<Self> {
        let bot = BotApi::new(
            cfg.telegram_api
                .as_deref()
                .unwrap_or("https://api.telegram.org"),
            &cfg.token,
        )?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            cfg,
            db,
            engine,
            bot,
            http,
            ready,
        })
    }

    /// Error text for logs. HTTP client errors embed the request URL, which
    /// contains the bot token: never log it.
    fn redact(&self, e: &dyn std::fmt::Display) -> String {
        crate::telegram::redact(&e.to_string(), &self.cfg.token)
    }

    async fn status(&self) -> Notice {
        let mut lines = Vec::new();
        let base = format!(
            "{}/api/status-page/{}",
            self.cfg.kuma_url, self.cfg.kuma_slug
        );
        let heart = format!(
            "{}/api/status-page/heartbeat/{}",
            self.cfg.kuma_url, self.cfg.kuma_slug
        );
        async fn get(http: &reqwest::Client, url: &str) -> Result<Value> {
            Ok(http
                .get(url)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?)
        }
        let (page, beats) = tokio::join!(get(&self.http, &base), get(&self.http, &heart));
        match (page, beats) {
            (Ok(page), Ok(beats)) => {
                let mut down = 0;
                let mut total = 0;
                let mut not_up = 0;
                for g in page
                    .get("publicGroupList")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let Some(monitors) = g.get("monitorList").and_then(Value::as_array) else {
                        continue;
                    };
                    if monitors.is_empty() {
                        continue;
                    }
                    lines.push(format!(
                        "— {}",
                        g.get("name").and_then(Value::as_str).unwrap_or("Servizi")
                    ));
                    for m in monitors {
                        total += 1;
                        let id = m.get("id").map(Value::to_string).unwrap_or_default();
                        let status = beats
                            .get("heartbeatList")
                            .and_then(|v| v.get(&id))
                            .and_then(Value::as_array)
                            .and_then(|a| a.last())
                            .and_then(|v| v.get("status"))
                            .and_then(Value::as_i64);
                        let icon = match status {
                            Some(1) => "🟢",
                            Some(0) => {
                                down += 1;
                                not_up += 1;
                                "🔴"
                            }
                            Some(2) => {
                                not_up += 1;
                                "🟡"
                            }
                            Some(3) => {
                                not_up += 1;
                                "🔵"
                            }
                            _ => {
                                not_up += 1;
                                "⚪"
                            }
                        };
                        let up = beats
                            .get("uptimeList")
                            .and_then(|v| v.get(format!("{id}_24")))
                            .and_then(Value::as_f64)
                            .filter(|x| (0.0..=1.0).contains(x))
                            .map(|x| format!(" · {:.1}% 24h", 100.0 * x))
                            .unwrap_or_default();
                        lines.push(format!(
                            "{icon} {}{up}",
                            m.get("name").and_then(Value::as_str).unwrap_or("?")
                        ));
                    }
                }
                let title = if total == 0 {
                    "❓ Nessun monitor nella pagina Kuma".into()
                } else if not_up == 0 {
                    "✅ Tutti i monitor risultano attivi".into()
                } else {
                    format!(
                        "⚠️ Kuma: {down} servizi giù, {} con stato non verde",
                        not_up - down
                    )
                };
                lines.insert(0, title);
            }
            (page, beats) => {
                let reason = page
                    .err()
                    .or(beats.err())
                    .map(|e| e.to_string())
                    .unwrap_or_default();
                warn!(url = %self.cfg.kuma_url, error = %reason, "Uptime Kuma status page not readable");
                lines.push("❓ Uptime Kuma non raggiungibile o pagina non valida.".into())
            }
        }
        lines.push(String::new());
        for (name, path) in &self.cfg.volumes {
            let line = match (fs2::available_space(path), fs2::total_space(path)) {
                (Ok(free), Ok(total)) if total > 0 => format!(
                    "💾 {name}: {:.0} GB liberi ({:.0}% usato)",
                    free as f64 / 1073741824.0,
                    100.0 * (1.0 - free as f64 / total as f64)
                ),
                _ => format!("💾 {name}: non leggibile"),
            };
            lines.push(line);
        }
        lines.push(format!("\n{}", local_time(now(), "%d/%m/%Y %H:%M")));
        Notice::text(lines.join("\n"))
    }

    async fn app(&self) -> Notice {
        match self.engine.projects().await {
            Err(_) => Notice::text("❓ Impossibile leggere i container Docker."),
            Ok(projects) => {
                let mut lines = vec!["Container Docker per progetto".to_owned()];
                for p in projects {
                    lines.push(format!(
                        "\n{}{}",
                        p.name,
                        if p.protected { " 🔒" } else { "" }
                    ));
                    for (name, icon) in p.containers {
                        lines.push(format!("  {icon} {name}"))
                    }
                }
                Notice::text(lines.join("\n"))
            }
        }
    }

    async fn update_menu(&self, project: Option<&str>) -> (Notice, Vec<Confirmation>) {
        if self.cfg.mode != Mode::Live {
            return (
                Notice::text("Modalità osservazione: gli aggiornamenti non sono abilitati."),
                vec![],
            );
        }
        let Ok(projects) = self.engine.projects().await else {
            return (
                Notice::text("❓ Impossibile verificare i progetti Docker."),
                vec![],
            );
        };
        let available: Vec<_> = projects
            .into_iter()
            .filter(|p| !p.protected && project.is_none_or(|name| name == p.name))
            .collect();
        if available.is_empty() {
            return (
                Notice::text("Nessun progetto aggiornabile trovato."),
                vec![],
            );
        }
        let mut notice = Notice::text("Quale progetto vuoi aggiornare?");
        let mut tokens = Vec::new();
        let ttl = self.cfg.confirm_ttl.as_secs();
        if available.len() > 40 {
            notice
                .text
                .push_str("\nPer gli altri, usa /aggiorna nome-progetto.")
        }
        for p in available.into_iter().take(40) {
            let c = Confirmation::new(Action::Update, &p.name, None, ttl);
            let name = format!(
                "{}{}",
                if self.cfg.policies.policy(&p.name) == Policy::Confirm {
                    "⚠️ "
                } else {
                    ""
                },
                p.name
            );
            notice.rows.push(vec![c.button(shorten(&name, 64))]);
            tokens.push(c);
        }
        (notice, tokens)
    }

    fn history(&self) -> Result<(Notice, Vec<Confirmation>)> {
        let mut lines = vec!["🕘 Storico aggiornamenti".to_owned()];
        let history = self.db.history(15)?;
        if history.is_empty() {
            lines.push("Nessuna operazione registrata.".into())
        }
        for (p, kind, state, time, _) in history {
            let date = local_time(time, "%d/%m %H:%M");
            lines.push(format!(
                "{date} · {p} · {} · {}",
                if kind == "update" {
                    "Aggiornamento"
                } else {
                    "Rollback"
                },
                state_label(&state)
            ));
        }
        let mut result = Notice::text(lines.join("\n"));
        let mut tokens = Vec::new();
        if self.cfg.mode == Mode::Live {
            for (p, id) in self
                .db
                .available_rollbacks()?
                .into_iter()
                .filter(|(p, _)| self.cfg.policies.policy(p) != Policy::Protected)
                .take(30)
            {
                let t = Confirmation::new(
                    Action::Rollback,
                    &p,
                    Some(id),
                    self.cfg.confirm_ttl.as_secs(),
                );
                result
                    .rows
                    .push(vec![t.button(shorten(&format!("⏪ {p}"), 64))]);
                tokens.push(t);
            }
        }
        Ok((result, tokens))
    }

    fn help(&self) -> Notice {
        let policies = &self.cfg.policies;
        let confirm = policies
            .confirm
            .iter()
            .filter(|p| policies.policy(p) == Policy::Confirm)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let protected = policies
            .protected
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        Notice::text(format!("🤖 TheoBot v{}\n\n/status — servizi e dischi\n/app — container per progetto\n/aggiorna [progetto] — aggiornamento manuale\n/storico — storico e rollback\n/help — comandi e politiche\n\nModalità: {}\nNessun aggiornamento automatico: ogni aggiornamento parte da un tuo pulsante.\nDoppia conferma: {confirm}\nProtetti: {protected}, progetto di TheoBot e servizi protetti rilevati.\nUna sola operazione alla volta. Verifica entro {} s.",env!("CARGO_PKG_VERSION"),if self.cfg.mode==Mode::Live{"attiva"}else{"osservazione"},self.cfg.verify_timeout.as_secs()))
    }

    pub async fn polling(&self) -> Result<()> {
        let commands = json!({"commands": [
            {"command": "status", "description": "Servizi e spazio sui dischi"},
            {"command": "app", "description": "Container per progetto"},
            {"command": "aggiorna", "description": "Aggiornamento manuale"},
            {"command": "storico", "description": "Storico e ripristino"},
            {"command": "help", "description": "Comandi e politiche"},
        ]});
        if let Err(e) = self
            .bot
            .call::<bool>("setMyCommands", commands, Duration::from_secs(15))
            .await
        {
            warn!(error = %self.redact(&e), "Could not register Telegram commands")
        }
        loop {
            let offset = self.db.telegram_offset()?;
            let request = json!({
                "offset": offset,
                "timeout": 45,
                "allowed_updates": ["message", "callback_query"],
            });
            let updates: Vec<Update> = match self
                .bot
                .call("getUpdates", request, Duration::from_secs(60))
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    // Includes 409 Conflict when another instance polls the same bot.
                    self.ready.set_poll(false);
                    warn!(error = %self.redact(&e), "Telegram polling failed; retrying");
                    sleep(Duration::from_secs(10)).await;
                    continue;
                }
            };
            // A successful long poll proves the token works and no other bot
            // instance is polling. Reachability of the owner chat is proven by
            // the outbox (delivery gate).
            self.ready.set_poll(true);
            for update in updates {
                let next = i32::try_from(update.update_id + 1).context("Update ID out of range")?;
                if let Some(m) = update
                    .message
                    .filter(|m| private_owner(&m.chat, m.from.as_ref().map(|u| u.id), &self.cfg))
                {
                    let text = m.text.unwrap_or_default().to_lowercase();
                    let mut parts = text.split_whitespace();
                    let (result, tokens) = match command(parts.next().unwrap_or_default()) {
                        "status" => (self.status().await, vec![]),
                        "app" => (self.app().await, vec![]),
                        "aggiorna" => self.update_menu(parts.next()).await,
                        "storico" => self.history()?,
                        "help" => (self.help(), vec![]),
                        _ => {
                            self.db.commit_message(next, None, &[])?;
                            continue;
                        }
                    };
                    self.db.commit_message(next, Some(&result), &tokens)?;
                } else if let Some(c) = update.callback_query.filter(|c| {
                    c.message
                        .as_ref()
                        .is_some_and(|m| private_owner(&m.chat, Some(c.from.id), &self.cfg))
                }) {
                    self.db.callback(
                        next,
                        c.data.as_deref().unwrap_or_default(),
                        &self.cfg.policies,
                        self.cfg.mode,
                        self.cfg.confirm_ttl.as_secs(),
                    )?;
                    let ack = json!({"callback_query_id": c.id});
                    if let Err(e) = self
                        .bot
                        .call::<bool>("answerCallbackQuery", ack, Duration::from_secs(15))
                        .await
                    {
                        warn!(error = %self.redact(&e), "Could not acknowledge callback")
                    }
                    // As in the Python bot, a used keyboard disappears; the
                    // outcome arrives as a new message. Failure is harmless:
                    // every button is single-use anyway.
                    if let Some(m) = c.message.as_ref() {
                        let clear = json!({
                            "chat_id": m.chat.id,
                            "message_id": m.message_id,
                            "reply_markup": {"inline_keyboard": []},
                        });
                        let _ = self
                            .bot
                            .call::<Value>("editMessageReplyMarkup", clear, Duration::from_secs(15))
                            .await;
                    }
                } else {
                    self.db.commit_message(next, None, &[])?
                }
            }
        }
    }

    pub async fn outbox(&self) -> Result<()> {
        loop {
            if let Some((id, notice, index)) = self.db.outbox_cursor()? {
                let chunks = split_message(&notice.text, 3500);
                let chunk = chunks
                    .get(index)
                    .ok_or_else(|| anyhow::anyhow!("Invalid durable outbox chunk checkpoint"))?
                    .clone();
                let last = index + 1 == chunks.len();
                let mut request = json!({"chat_id": self.cfg.chat_id, "text": chunk});
                if last && !notice.rows.is_empty() {
                    let rows: Vec<Vec<Value>> = notice
                        .rows
                        .iter()
                        .map(|row| {
                            row.iter()
                                .map(|b| json!({"text": b.text, "callback_data": b.data}))
                                .collect()
                        })
                        .collect();
                    request["reply_markup"] = json!({"inline_keyboard": rows});
                }
                match self
                    .bot
                    .call::<Value>("sendMessage", request, Duration::from_secs(20))
                    .await
                {
                    Ok(_) => {
                        self.db.advance_outbox(id, index, last)?;
                        self.ready.set_delivery(true);
                    }
                    Err(e) => {
                        // Network outage or a blocked owner chat: retain the
                        // notification, suspend new updates, never restoration.
                        self.ready.set_delivery(false);
                        warn!(error = %self.redact(&e), "Telegram delivery failed; durable outbox will retry");
                        sleep(Duration::from_secs(15)).await;
                    }
                }
            } else {
                let _ = timeout(Duration::from_secs(1), self.db.message_ready.notified()).await;
            }
        }
    }
}

/// Format a Unix time in the container time zone (TZ, Europe/Rome on the NAS).
pub fn local_time(seconds: i64, format: &str) -> String {
    jiff::Timestamp::from_second(seconds)
        .map(|t| {
            t.to_zoned_datetime(jiff::tz::TimeZone::system())
                .strftime(format)
                .to_string()
        })
        .unwrap_or_default()
}

pub fn redact(text: &str, token: &str) -> String {
    let mut out = text.replace(token, "<token>");
    if let Some((id, _)) = token.split_once(':') {
        out = out.replace(&token[id.len() + 1..], "<token>");
    }
    out.chars().take(400).collect()
}

pub fn split_message(text: &str, limit: usize) -> Vec<String> {
    assert!(limit >= 2);
    let mut result = Vec::new();
    let mut buf = String::new();
    let mut units = 0;
    for ch in text.chars() {
        let n = ch.len_utf16();
        if units + n > limit {
            result.push(std::mem::take(&mut buf));
            units = 0
        }
        buf.push(ch);
        units += n;
    }
    if !buf.is_empty() {
        result.push(buf)
    }
    if result.is_empty() {
        result.push("—".into())
    }
    result
}
