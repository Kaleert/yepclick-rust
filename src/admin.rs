use crate::{
    App, Event, Ordering, Session, html, now,
    telegram::{button, keyboard, styled},
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sqlx::Row;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Default)]
pub struct Draft {
    post: Option<(i64, i64)>,
    markup: Option<Value>,
    audience: Audience,
    stage: Stage,
    preview: Vec<i64>,
    prompt: Option<i64>,
}

#[derive(Clone, Copy, Default)]
enum Stage {
    #[default]
    Post,
    Buttons,
    Preview,
}

#[derive(Clone, Copy, Default)]
enum Audience {
    #[default]
    All,
    Whales,
    Active,
    New,
}

impl Audience {
    fn predicate(self) -> &'static str {
        match self {
            Self::All => "TRUE",
            Self::Whales => "total_donated_stars > 0",
            Self::Active => "clicks > 0",
            Self::New => "created_at > NOW() - INTERVAL 3 DAY",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => "ВСЕ ТГ ЮЗЕРЫ",
            Self::Whales => "ДОНАТЕРЫ",
            Self::Active => "АКТИВНЫЕ (>0 кликов)",
            Self::New => "НОВЫЕ (<3 дн)",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::All => Self::Whales,
            Self::Whales => Self::Active,
            Self::Active => Self::New,
            Self::New => Self::All,
        }
    }
}

impl App {
    pub async fn help(&self, event: &Event<'_>) -> Result<()> {
        let mut text =
            "<b>Список доступных команд</b>\n\n/start — меню\n/top — рейтинг\n/help — справка"
                .to_owned();
        if event.user == self.admin {
            text.push_str("\n/give &lt;userId&gt; &lt;amount&gt;\n/take &lt;userId&gt; &lt;amount&gt;\n/hide &lt;userId&gt;\n/unhide &lt;userId&gt;\n/stats\n/refund &lt;userId&gt; &lt;chargeId&gt;\n/global add|sub|set &lt;amount&gt;\n/admin utm\n/broadcast");
        }
        self.reply(event, &text).await
    }

    pub async fn admin_command(
        &self,
        event: &Event<'_>,
        command: &str,
        args: &[&str],
    ) -> Result<()> {
        let reply = match (command, args) {
            ("/admin", ["utm"]) => return self.sources(event, 1).await,
            ("/broadcast", []) => return self.broadcast_start(event).await,
            ("/stats", []) => {
                let stats = sqlx::query("SELECT COUNT(*) AS users_count, CAST(COALESCE(SUM(clicks),0) AS SIGNED) AS total,
                    CAST(COALESCE(SUM(boost_until > ?),0) AS SIGNED) AS boosts FROM users")
                    .bind(now()).fetch_one(&self.pool).await?;
                format!(
                    "📈 <b>АДМИН-ПАНЕЛЬ: БЕССМЫСЛЕННОСТЬ</b>\n\n👥 Всего юзеров: <b>{}</b>\n👆 Суммарно кликов: <b>{}</b>\n🔥 Активных бустов: <b>{}</b>",
                    stats.try_get::<i64, _>("users_count")?,
                    stats.try_get::<i64, _>("total")?,
                    stats.try_get::<i64, _>("boosts")?
                )
            }
            ("/global", [action, amount]) => {
                let Ok(amount) = amount.parse::<i64>() else {
                    return self.help(event).await;
                };
                match *action {
                    "add" => {
                        let current = self
                            .global
                            .fetch_add(amount, Ordering::Relaxed)
                            .wrapping_add(amount);
                        format!(
                            "✅ Глобальный счетчик увеличен на {amount}.\nТекущий: <b>{current}</b>"
                        )
                    }
                    "sub" => {
                        let current = self
                            .global
                            .fetch_sub(amount, Ordering::Relaxed)
                            .wrapping_sub(amount);
                        format!(
                            "✅ Глобальный счетчик уменьшен на {amount}.\nТекущий: <b>{current}</b>"
                        )
                    }
                    "set" => {
                        self.global.store(amount, Ordering::Relaxed);
                        format!("✅ Глобальный счетчик жестко установлен на <b>{amount}</b>")
                    }
                    _ => return self.help(event).await,
                }
            }
            ("/refund", [user, charge]) => {
                let Ok(user) = user.parse::<i64>() else {
                    return self.help(event).await;
                };
                return self.refund(event, user, charge).await;
            }
            ("/give" | "/take", [user, amount]) => {
                let (Ok(user), Ok(amount)) = (user.parse::<i64>(), amount.parse::<i64>()) else {
                    return self.help(event).await;
                };
                let mut tx = self.pool.begin().await?;
                let clicks: Option<i64> =
                    sqlx::query_scalar("SELECT clicks FROM users WHERE id = ? FOR UPDATE")
                        .bind(user)
                        .fetch_optional(&mut *tx)
                        .await?;
                let Some(clicks) = clicks else {
                    return self.reply(event, "❌ Юзер не найден в БД.").await;
                };
                let (balance, reply) = if command == "/give" {
                    (
                        clicks.saturating_add(amount),
                        format!("✅ Начислено {amount} кликов юзеру {user}"),
                    )
                } else {
                    (
                        clicks.saturating_sub(amount).max(0),
                        format!("✅ Отнято {amount} кликов у юзера {user}"),
                    )
                };
                sqlx::query("UPDATE users SET clicks = ? WHERE id = ?")
                    .bind(balance)
                    .bind(user)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                reply
            }
            ("/hide" | "/unhide", [user]) => {
                let Ok(user) = user.parse::<i64>() else {
                    return self.help(event).await;
                };
                let mut tx = self.pool.begin().await?;
                let hidden: Option<bool> =
                    sqlx::query_scalar("SELECT hidden_from_top FROM users WHERE id = ? FOR UPDATE")
                        .bind(user)
                        .fetch_optional(&mut *tx)
                        .await?;
                let Some(hidden) = hidden else {
                    return self.reply(event, "❌ Юзер не найден в БД.").await;
                };
                let hidden = command == "/hide" && !hidden;
                sqlx::query("UPDATE users SET hidden_from_top = ? WHERE id = ?")
                    .bind(hidden)
                    .bind(user)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                if command == "/unhide" {
                    format!("✅ Юзер {user} <b>ВОЗВРАЩЕН</b> в топ.")
                } else {
                    format!(
                        "✅ Статус юзера {user} в ТОПе изменен на: <b>{}</b>",
                        if hidden {
                            "СКРЫТ"
                        } else {
                            "ОТОБРАЖАЕТСЯ"
                        }
                    )
                }
            }
            _ => return self.help(event).await,
        };
        self.reply(event, &reply).await
    }

    async fn sources(&self, event: &Event<'_>, page: i64) -> Result<()> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM utm_sources")
            .fetch_one(&self.pool)
            .await?;
        let pages = ((count + 9) / 10).max(1);
        let page = page.clamp(1, pages);
        let ids: Vec<String> =
            sqlx::query_scalar("SELECT id FROM utm_sources ORDER BY id LIMIT 10 OFFSET ?")
                .bind((page - 1) * 10)
                .fetch_all(&self.pool)
                .await?;
        let mut rows: Vec<_> = ids
            .iter()
            .map(|id| vec![button(&format!("🔗 {id}"), &format!("utm:stats:{id}"))])
            .collect();
        let mut arrows = Vec::new();
        if page > 1 {
            arrows.push(button("⬅️ Назад", &format!("utm:page:{}", page - 1)));
        }
        if page < pages {
            arrows.push(button("Вперёд ➡️", &format!("utm:page:{}", page + 1)));
        }
        if !arrows.is_empty() {
            rows.push(arrows);
        }
        rows.push(vec![styled("➕ Добавить источник", "utm:add", "success")]);
        self.show(event, &format!("📢 <b>Управление источниками (UTM)</b>\n\n<i>Ваши рекламные ссылки.</i>\n\nСтраница {page}/{pages}"),keyboard(rows)).await
    }

    pub async fn source_create(&self, event: &Event<'_>, input: &str) -> Result<()> {
        let id: String = input
            .to_ascii_lowercase()
            .chars()
            .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_')
            .collect();
        if id.is_empty()
            || id.len() > 64 - "utm:stats:".len()
            || sqlx::query("INSERT IGNORE INTO utm_sources (id) VALUES (?)")
                .bind(&id)
                .execute(&self.pool)
                .await?
                .rows_affected()
                == 0
        {
            return self
                .reply(event, "❌ Недопустимое или уже занятое имя.")
                .await;
        }
        self.reply(event,&format!("✅ Источник <b>{id}</b> создан!\nСсылка:\n<code>https://t.me/{}?start=utm_{id}</code>", self.bot_name)).await?;
        self.sources(event, 1).await
    }

    pub async fn source_callback(&self, event: &Event<'_>, data: &str) -> Result<()> {
        match data.split_once(':') {
            None if data == "add" => {
                self.remember(event, Session::Source).await;
                self.show(
                    event,
                    "📝 Введите уникальное название (a-z, 0-9). Например: <code>tiktok</code>",
                    keyboard(vec![vec![styled("❌ Отмена", "utm:page:1", "danger")]]),
                )
                .await
            }
            Some(("page", page)) => {
                self.take_session(event).await;
                self.sources(event, page.parse().unwrap_or(1)).await
            }
            Some(("del", id)) => {
                sqlx::query("DELETE FROM utm_sources WHERE id = ?")
                    .bind(id)
                    .execute(&self.pool)
                    .await?;
                self.sources(event, 1).await
            }
            Some(("stats", id)) => {
                let exists: bool =
                    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM utm_sources WHERE id = ?)")
                        .bind(id)
                        .fetch_one(&self.pool)
                        .await?;
                if !exists {
                    return Ok(());
                }
                let stats = sqlx::query("SELECT COUNT(*) AS users_count, CAST(COALESCE(SUM(clicks > 0),0) AS SIGNED) AS active,
                    CAST(COALESCE(SUM(total_donated_stars > 0),0) AS SIGNED) AS buyers,
                    CAST(COALESCE(SUM(total_donated_stars),0) AS SIGNED) AS stars FROM users WHERE utm_source = ?")
                    .bind(id).fetch_one(&self.pool).await?;
                let users: i64 = stats.try_get("users_count")?;
                let active: i64 = stats.try_get("active")?;
                let buyers: i64 = stats.try_get("buyers")?;
                let stars: i64 = stats.try_get("stars")?;
                let percent = |value| 100.0 * value as f64 / users.max(1) as f64;
                self.show(event, &format!("📊 <b>Статистика: {escaped}</b>\n\n👥 Пришло юзеров: <b>{users}</b>\n🚀 Кликнули хоть раз: <b>{active}</b> <i>({:.1}%)</i>\n💰 Задонатили: <b>{buyers}</b> <i>({:.1}%)</i>\n⭐ Принесли звезд: <b>{stars} ⭐️</b>\n\n<i>🔗 Ссылка:</i>\n<code>https://t.me/{}?start=utm_{escaped}</code>",
                    percent(active),percent(buyers),self.bot_name,escaped=html(id)),
                    keyboard(vec![vec![styled("🗑 Удалить",&format!("utm:del:{id}"),"danger")],
                        vec![button("⬅️ Назад","utm:page:1")]])).await
            }
            _ => Ok(()),
        }
    }

    async fn delete(&self, chat: i64, message: i64) {
        if message != 0 {
            let _ = self
                .api
                .call(
                    "deleteMessage",
                    json!({"chat_id":chat,"message_id":message}),
                )
                .await;
        }
    }

    async fn broadcast_start(&self, event: &Event<'_>) -> Result<()> {
        if let Some(Session::Broadcast(mut old)) = self.take_session(event).await {
            self.clear_preview(event.chat, &mut old).await;
            if let Some(prompt) = old.prompt {
                self.delete(event.chat, prompt).await;
            }
        }
        self.delete(event.chat, event.message).await;
        let prompt = self
            .api
            .message(
                event.chat,
                "Отправьте мне пост, который вы хотите разослать всем юзерам (поддерживает медиа):",
                Some(keyboard(vec![vec![styled(
                    "❌ Отмена",
                    "bc:cancel",
                    "danger",
                )]])),
            )
            .await?;
        self.remember(
            event,
            Session::Broadcast(Draft {
                prompt: prompt["message_id"].as_i64(),
                ..Draft::default()
            }),
        )
        .await;
        Ok(())
    }

    pub async fn broadcast_input(
        &self,
        event: &Event<'_>,
        input: &str,
        mut draft: Draft,
    ) -> Result<()> {
        match draft.stage {
            Stage::Post => {
                draft.post = Some((event.chat, event.message));
                if let Some(prompt) = draft.prompt.take() {
                    self.delete(event.chat, prompt).await;
                }
                self.preview(event, draft, false).await
            }
            Stage::Buttons => {
                self.delete(event.chat, event.message).await;
                let Some(markup) = parse_buttons(input) else {
                    self.remember(event, Session::Broadcast(draft)).await;
                    return self
                        .reply(
                            event,
                            "❌ Ошибка парсинга кнопок. Проверьте формат. Попробуйте еще раз:",
                        )
                        .await;
                };
                draft.markup = Some(markup);
                self.preview(event, draft, false).await
            }
            Stage::Preview => {
                self.remember(event, Session::Broadcast(draft)).await;
                Ok(())
            }
        }
    }

    pub async fn broadcast_callback(
        self: &Arc<Self>,
        event: &Event<'_>,
        action: &str,
    ) -> Result<(Option<String>, bool)> {
        let Some(Session::Broadcast(mut draft)) = self.take_session(event).await else {
            return Ok((None, false));
        };
        match action {
            "toggle_filter" => {
                draft.audience = draft.audience.next();
                self.preview(event, draft, true).await?;
            }
            "edit:msg" => {
                self.clear_preview(event.chat, &mut draft).await;
                draft.stage = Stage::Post;
                let prompt = self
                    .api
                    .message(
                        event.chat,
                        "Отправьте новое сообщение для рассылки:",
                        Some(keyboard(vec![vec![styled(
                            "❌ Отмена",
                            "bc:cancel",
                            "danger",
                        )]])),
                    )
                    .await?;
                draft.prompt = prompt["message_id"].as_i64();
                self.remember(event, Session::Broadcast(draft)).await;
            }
            "edit:btn" => {
                draft.stage = Stage::Buttons;
                self.remember(event, Session::Broadcast(draft)).await;
                self.show(event,"Отправьте кнопки в формате:\n\nОплатить - https://t.me/...\nКнопка 2 - data_123",
                    keyboard(vec![vec![styled("❌ Отмена","bc:cancel_btn_edit","danger")]])).await?;
            }
            "cancel_btn_edit" => self.preview(event, draft, true).await?,
            "del:btn" => {
                draft.markup = None;
                self.preview(event, draft, false).await?;
            }
            "cancel" => {
                self.clear_preview(event.chat, &mut draft).await;
                if let Some(prompt) = draft.prompt {
                    self.delete(event.chat, prompt).await;
                }
                return Ok((Some("🚫 Рассылка отменена.".into()), false));
            }
            "start" if matches!(draft.stage, Stage::Preview | Stage::Buttons) => {
                self.clear_preview(event.chat, &mut draft).await;
                let app = Arc::clone(self);
                let chat = event.chat;
                tokio::spawn(async move {
                    if let Err(error) = app.deliver_broadcast(chat, draft).await {
                        eprintln!("Broadcast: {error:#}");
                        let _ = app
                            .api
                            .message(chat, "❌ Не удалось завершить рассылку.", None)
                            .await;
                    }
                });
                return Ok((
                    Some("✅ Рассылка запущена! Отчет придет в этот чат.".into()),
                    false,
                ));
            }
            _ => self.remember(event, Session::Broadcast(draft)).await,
        }
        Ok((None, false))
    }

    async fn clear_preview(&self, chat: i64, draft: &mut Draft) {
        for id in draft.preview.drain(..) {
            self.delete(chat, id).await;
        }
    }

    async fn preview(&self, event: &Event<'_>, mut draft: Draft, edit: bool) -> Result<()> {
        let Some(post) = draft.post else {
            bail!("missing broadcast post");
        };
        let count: i64 = sqlx::query_scalar(&format!(
            "SELECT COUNT(*) FROM users WHERE {}",
            draft.audience.predicate()
        ))
        .fetch_one(&self.pool)
        .await?;
        let markup = keyboard(vec![
            vec![styled(
                &format!("🎯 Аудитория: {} ({count} чел.)", draft.audience.label()),
                "bc:toggle_filter",
                "primary",
            )],
            vec![
                styled("📝 Изм. пост", "bc:edit:msg", "primary"),
                styled("⌨️ Кнопки", "bc:edit:btn", "primary"),
                styled("🗑 Удал. кнопки", "bc:del:btn", "danger"),
            ],
            vec![
                styled("✅ ЗАПУСТИТЬ", "bc:start", "success"),
                styled("❌ Отмена", "bc:cancel", "danger"),
            ],
        ]);
        let text = "⚙️ <b>Управление рассылкой:</b>\n<i>Нажимайте кнопки ниже для настройки. Сообщение обновляется без спама.</i>";
        draft.stage = Stage::Preview;
        if edit && draft.preview.last() == Some(&event.message) {
            self.show(event, text, markup).await?;
        } else {
            self.clear_preview(event.chat, &mut draft).await;
            let header = self
                .api
                .message(event.chat, "👀 <b>Предпросмотр рассылки:</b>", None)
                .await?;
            if let Some(id) = header["message_id"].as_i64() {
                draft.preview.push(id);
            }
            let preview = self
                .copy_post(event.chat, post, draft.markup.as_ref())
                .await?;
            if let Some(id) = preview["message_id"].as_i64() {
                draft.preview.push(id);
            }
            let control = self.api.message(event.chat, text, Some(markup)).await?;
            if let Some(id) = control["message_id"].as_i64() {
                draft.preview.push(id);
            }
        }
        self.remember(event, Session::Broadcast(draft)).await;
        Ok(())
    }

    async fn copy_post(
        &self,
        chat: i64,
        (from, message): (i64, i64),
        markup: Option<&Value>,
    ) -> Result<Value> {
        let mut params = json!({"chat_id":chat,"from_chat_id":from,"message_id":message});
        if let Some(markup) = markup {
            params["reply_markup"] = markup.clone();
            self.api.call("copyMessage", params).await
        } else {
            self.api.call("forwardMessage", params).await
        }
    }

    async fn audience(&self, audience: Audience) -> Result<Vec<i64>> {
        Ok(sqlx::query_scalar(&format!(
            "SELECT id FROM users WHERE {}",
            audience.predicate()
        ))
        .fetch_all(&self.pool)
        .await?)
    }

    async fn deliver_broadcast(&self, admin_chat: i64, draft: Draft) -> Result<()> {
        let post = draft.post.context("missing broadcast post")?;
        let started = Instant::now();
        let targets = self.audience(draft.audience).await?;
        let mut success = 0;
        for &chat in &targets {
            if self
                .copy_post(chat, post, draft.markup.as_ref())
                .await
                .is_ok()
            {
                success += 1;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        self.api.message(admin_chat,&format!("📊 <b>Рассылка завершена!</b>\n\nВсего попыток: <b>{}</b>\n✅ Успешно доставлено: <b>{success}</b>\n❌ Ошибки / Заблочили: <b>{}</b>\n⏱ Время выполнения: <b>{:.1} сек.</b>",
            targets.len(),targets.len()-success,started.elapsed().as_secs_f64()),None).await?;
        Ok(())
    }

    pub async fn broadcast_text(&self, text: &str) -> Result<()> {
        for chat in self.audience(Audience::All).await? {
            let _ = self.api.message(chat, text, None).await;
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        Ok(())
    }
}

fn parse_buttons(input: &str) -> Option<Value> {
    let mut rows = Vec::new();
    for line in input.lines().filter(|line| !line.trim().is_empty()) {
        let (label, target) = line.split_once('-')?;
        let (label, target) = (label.trim(), target.trim());
        if label.is_empty() || target.is_empty() {
            return None;
        }
        let valid_url = reqwest::Url::parse(target)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https" | "tg"));
        let button = if valid_url {
            json!({"text":label,"url":target})
        } else if target.len() <= 64 {
            button(label, target)
        } else {
            return None;
        };
        rows.push(vec![button]);
    }
    (!rows.is_empty()).then(|| keyboard(rows))
}
