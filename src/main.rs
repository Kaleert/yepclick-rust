mod admin;
mod backup;
mod db;
mod game;
mod shop;
mod telegram;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sqlx::{MySqlPool, mysql::MySqlPoolOptions};
use std::{
    collections::HashMap,
    env,
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
    time::{Duration, Instant},
};
use telegram::{ApiError, Telegram, html};
use tokio::sync::Mutex;

struct App {
    api: Telegram,
    pool: MySqlPool,
    global: AtomicI64,
    bot_name: String,
    admin: i64,
    logs: Option<i64>,
    sessions: Mutex<HashMap<(i64, i64), (Instant, Session)>>,
    last_facts: Mutex<HashMap<i64, usize>>,
}

enum Session {
    Donate,
    Source,
    Broadcast(admin::Draft),
}

struct Event<'a> {
    user: i64,
    name: &'a str,
    chat: i64,
    message: i64,
    callback: Option<&'a str>,
}

impl App {
    async fn show(&self, event: &Event<'_>, text: &str, markup: Value) -> Result<()> {
        if event.callback.is_some() && event.message != 0 {
            self.api
                .call(
                    "editMessageText",
                    json!({"chat_id":event.chat,"message_id":event.message,
                "text":text,"parse_mode":"HTML","reply_markup":markup,
                "link_preview_options":{"is_disabled":true}}),
                )
                .await?;
        } else {
            self.api.message(event.chat, text, Some(markup)).await?;
        }
        Ok(())
    }

    async fn reply(&self, event: &Event<'_>, text: &str) -> Result<()> {
        self.api.message(event.chat, text, None).await?;
        Ok(())
    }

    async fn log(&self, text: &str) {
        if let Some(chat) = self.logs
            && let Err(error) = self.api.message(chat, text, None).await
        {
            eprintln!("Admin log: {error:#}");
        }
    }

    async fn remember(&self, event: &Event<'_>, session: Session) {
        self.sessions
            .lock()
            .await
            .insert((event.user, event.chat), (Instant::now(), session));
    }

    async fn take_session(&self, event: &Event<'_>) -> Option<Session> {
        let mut sessions = self.sessions.lock().await;
        sessions.retain(|_, (since, _)| since.elapsed() < Duration::from_secs(1800));
        sessions
            .remove(&(event.user, event.chat))
            .map(|(_, session)| session)
    }

    async fn update(self: &Arc<Self>, update: &Value) -> Result<()> {
        if let Some(id) = update["pre_checkout_query"]["id"].as_str() {
            return self.checkout(id, &update["pre_checkout_query"]).await;
        }
        let callback = &update["callback_query"];
        let message = if callback.is_object() {
            &callback["message"]
        } else {
            &update["message"]
        };
        let from = if callback.is_object() {
            &callback["from"]
        } else {
            &message["from"]
        };
        let (Some(user), Some(chat)) = (from["id"].as_i64(), message["chat"]["id"].as_i64()) else {
            return Ok(());
        };
        let event = Event {
            user,
            chat,
            name: from["first_name"].as_str().unwrap_or_default(),
            message: message["message_id"].as_i64().unwrap_or_default(),
            callback: callback["id"].as_str(),
        };
        if message["successful_payment"].is_object() {
            return self.payment(&event, &message["successful_payment"]).await;
        }
        if let Some(id) = event.callback {
            let data = callback["data"].as_str().unwrap_or_default();
            let response = self.callback(&event, data).await;
            let (text, alert) = match &response {
                Ok((text, alert)) => (text.as_deref(), *alert),
                Err(_) => (Some("Не удалось обработать запрос."), true),
            };
            let ack = self.api.answer(id, text, alert).await;
            response?;
            return ack;
        }
        let input = message["text"].as_str().unwrap_or_default().trim();
        let mut args = input.split_whitespace();
        if let Some(command) = args.next().filter(|text| text.starts_with('/')) {
            let (command, to) = command.split_once('@').unwrap_or((command, &self.bot_name));
            if !to.eq_ignore_ascii_case(&self.bot_name) {
                return Ok(());
            }
            let args: Vec<_> = args.collect();
            match command {
                "/start" => self.start(&event, args.first().copied()).await?,
                "/top" => self.top(&event).await?,
                "/help" => self.help(&event).await?,
                "/give" | "/take" | "/hide" | "/unhide" | "/stats" | "/global" | "/refund"
                | "/admin" | "/broadcast"
                    if user == self.admin =>
                {
                    self.admin_command(&event, command, &args).await?
                }
                _ => {}
            }
        } else {
            match self.take_session(&event).await {
                Some(Session::Donate) => self.donate(&event, input).await?,
                Some(Session::Source) if user == self.admin => {
                    self.source_create(&event, input).await?
                }
                Some(Session::Broadcast(draft)) if user == self.admin => {
                    self.broadcast_input(&event, input, draft).await?
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn callback(
        self: &Arc<Self>,
        event: &Event<'_>,
        data: &str,
    ) -> Result<(Option<String>, bool)> {
        let mut response = (None, false);
        match data {
            "click" => response.0 = Some(self.click(event).await?),
            "back_to_main" => {
                let user = self.user(event, None, None).await?.0;
                self.menu(event, &user, Some("Добро пожаловать назад."))
                    .await?;
            }
            "top" => self.top(event).await?,
            "casino_menu" => self.casino_menu(event).await?,
            "shop" => {
                self.take_session(event).await;
                self.shop(event).await?;
            }
            "donate_custom" => self.start_donate(event).await?,
            _ if data.starts_with("casino:") => response = self.casino(event, &data[7..]).await?,
            _ if data.starts_with("buy:") => self.buy(event, &data[4..]).await?,
            _ if event.user == self.admin && data.starts_with("utm:") => {
                self.source_callback(event, &data[4..]).await?
            }
            _ if event.user == self.admin && data.starts_with("bc:") => {
                response = self.broadcast_callback(event, &data[3..]).await?
            }
            _ => {}
        }
        Ok(response)
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<()> {
    let token = env::var("TELEGRAM_BOT_TOKEN").context("set TELEGRAM_BOT_TOKEN")?;
    let api = Telegram::new(
        &env::var("TELEGRAM_API_URL").unwrap_or_else(|_| "https://api.telegram.org".into()),
        &token,
    )?;
    let database_url = env::var("DATABASE_URL").context("set DATABASE_URL")?;
    let admin = env::var("YEPCLICK_ADMIN_ID")
        .context("set YEPCLICK_ADMIN_ID")?
        .parse::<i64>()?;
    ensure!(admin > 0, "invalid YEPCLICK_ADMIN_ID");
    let logs = env::var("YEPCLICK_LOGS_CHAT_ID")
        .ok()
        .map(|id| id.parse::<i64>())
        .transpose()?;
    let me = api.call("getMe", json!({})).await?;
    let bot_name = me["username"]
        .as_str()
        .context("getMe result lacks username")?
        .to_owned();
    let webhook = api.call("getWebhookInfo", json!({})).await?;
    ensure!(
        webhook["url"].as_str() == Some(""),
        "bot must have an empty webhook URL for polling"
    );
    let pool = MySqlPoolOptions::new()
        .max_connections(8)
        .connect(&database_url)
        .await
        .context("connect to MariaDB")?;
    let global = db::init(&pool).await?;
    let app = Arc::new(App {
        api,
        pool,
        global: AtomicI64::new(global),
        bot_name,
        admin,
        logs,
        sessions: Mutex::new(HashMap::new()),
        last_facts: Mutex::new(HashMap::new()),
    });
    if env::var("YEPCLICK_BACKUPS").as_deref() == Ok("1") {
        tokio::spawn(backup::run(app.clone(), database_url));
    }
    eprintln!("YepClick ready in polling mode");
    tokio::select! {
        result = run(&app) => result?,
        result = tokio::signal::ctrl_c() => result?,
    }
    Ok(())
}

async fn run(app: &Arc<App>) -> Result<()> {
    let mut offset = 0;
    let mut polling_confirmed = false;
    let allowed = ["message", "callback_query", "pre_checkout_query"];
    loop {
        match app
            .api
            .call(
                "getUpdates",
                json!({"offset":offset, "timeout":20, "allowed_updates":allowed}),
            )
            .await
        {
            Ok(updates) => {
                if let Some(updates) = updates.as_array() {
                    if !polling_confirmed {
                        eprintln!("Telegram polling confirmed");
                        polling_confirmed = true;
                    }
                    for update in updates {
                        if let Some(id) = update["update_id"].as_i64() {
                            if id < offset {
                                continue;
                            }
                            if let Err(error) = app.update(update).await {
                                eprintln!("Telegram update {id}: {error:#}");
                            }
                            offset = id + 1;
                        }
                    }
                    if updates.is_empty() {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            Err(error) => {
                if error
                    .downcast_ref::<ApiError>()
                    .is_some_and(|e| matches!(e.code, 401 | 404 | 409))
                {
                    return Err(error);
                }
                eprintln!("Polling: {error:#}");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
