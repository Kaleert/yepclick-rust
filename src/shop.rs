use crate::{
    App, Event, Ordering, Session, html, now,
    telegram::{button, keyboard},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::sync::Arc;

fn valid_payment(payload: &str, stars: i64, currency: &str) -> bool {
    currency == "XTR"
        && match payload {
            "boost_buy" => stars == 49,
            "curse_buy" => stars == 500,
            "donate_buy" => (1..=10_000).contains(&stars),
            _ => false,
        }
}

impl App {
    pub async fn shop(&self, event: &Event<'_>) -> Result<()> {
        self.show(event, "🛒 <b>Магазин бессмысленности</b>\n\nНикаких пожизненных покупок. Только временная эффективность, альтруизм и чистая токсичность.",
            keyboard(vec![vec![button("🔥 Огненная смазка (x2 на 24ч) [49 ⭐️]", "buy:boost")],
                vec![button("🤬 Отнять 100к у всех [500 ⭐️]", "buy:curse")],
                vec![button("🍕 Задонатить любую сумму", "donate_custom")],
                vec![button("🔙 Назад", "back_to_main")]])).await
    }

    async fn invoice(
        &self,
        event: &Event<'_>,
        title: &str,
        description: &str,
        payload: &str,
        stars: i64,
    ) -> Result<()> {
        self.api.call("sendInvoice", json!({"chat_id":event.chat,"title":title,"description":description,
            "payload":payload,"provider_token":"","currency":"XTR","prices":[{"label":title,"amount":stars}]})).await?;
        Ok(())
    }

    pub async fn buy(&self, event: &Event<'_>, item: &str) -> Result<()> {
        match item {
            "boost" => {
                self.invoice(
                    event,
                    "Огненная смазка",
                    "Клики x2 на 24 часа.",
                    "boost_buy",
                    49,
                )
                .await
            }
            "curse" => {
                self.invoice(
                    event,
                    "Глобальное проклятие",
                    "Отнимет 100 000 кликов от глобального счетчика человечества.",
                    "curse_buy",
                    500,
                )
                .await
            }
            _ => Ok(()),
        }
    }

    pub async fn start_donate(&self, event: &Event<'_>) -> Result<()> {
        self.remember(event, Session::Donate).await;
        self.show(event, "🍕 <b>Добровольное пожертвование</b>\n\nНапиши в чат сумму в ⭐️ (Telegram Stars), которую хочешь скинуть в пустоту (от 1 до 10000):",
            keyboard(vec![vec![button("❌ Отмена", "shop")]])).await
    }

    pub async fn donate(&self, event: &Event<'_>, input: &str) -> Result<()> {
        match input.parse::<i64>() {
            Ok(amount) if (1..=10_000).contains(&amount) => {
                self.invoice(
                    event,
                    &format!("Пожертвование: {amount} ⭐️"),
                    "Добровольное пожертвование админу. Взамен вы не получите ничего.",
                    "donate_buy",
                    amount,
                )
                .await
            }
            Ok(_) => {
                self.reply(
                    event,
                    "❌ Сумма должна быть от 1 до 10000 ⭐️. Попробуй заново.",
                )
                .await
            }
            Err(_) => {
                self.reply(
                    event,
                    "❌ Это не число! Введи количество звезд (например, 100).",
                )
                .await
            }
        }
    }

    pub async fn checkout(&self, id: &str, checkout: &Value) -> Result<()> {
        let ok = valid_payment(
            checkout["invoice_payload"].as_str().unwrap_or_default(),
            checkout["total_amount"].as_i64().unwrap_or_default(),
            checkout["currency"].as_str().unwrap_or_default(),
        );
        let mut request = json!({"pre_checkout_query_id":id,"ok":ok});
        if !ok {
            request["error_message"] =
                json!("Счёт недействителен. Открой магазин и попробуй снова.");
        }
        self.api.call("answerPreCheckoutQuery", request).await?;
        Ok(())
    }

    pub async fn payment(self: &Arc<Self>, event: &Event<'_>, payment: &Value) -> Result<()> {
        let payload = payment["invoice_payload"]
            .as_str()
            .context("missing payment payload")?;
        let stars = payment["total_amount"]
            .as_i64()
            .context("missing payment amount")?;
        let charge = payment["telegram_payment_charge_id"]
            .as_str()
            .context("missing charge ID")?;
        ensure!(
            !charge.is_empty() && charge.len() <= 255,
            "invalid charge ID"
        );
        ensure!(
            valid_payment(
                payload,
                stars,
                payment["currency"].as_str().unwrap_or_default()
            ),
            "invalid payment amount or currency"
        );
        self.user(event, None, None).await?;
        let mut tx = self.pool.begin().await?;
        // The old Java database only remembers each user's latest charge.
        let last: Option<String> =
            sqlx::query_scalar("SELECT last_charge_id FROM users WHERE id = ? FOR UPDATE")
                .bind(event.user)
                .fetch_one(&mut *tx)
                .await?;
        let inserted =
            sqlx::query("INSERT IGNORE INTO yepclick_processed_payments (charge_id) VALUES (?)")
                .bind(charge.as_bytes())
                .execute(&mut *tx)
                .await?
                .rows_affected()
                == 1;
        if !inserted || last.as_deref() == Some(charge) {
            tx.commit().await?;
            return Ok(());
        }
        let boost = (payload == "boost_buy").then(|| now() + 86400);
        sqlx::query("UPDATE users SET last_charge_id = ?, total_donated_stars = total_donated_stars + ?, boost_until = COALESCE(?, boost_until) WHERE id = ?")
            .bind(charge).bind(stars).bind(boost).bind(event.user).execute(&mut *tx).await?;
        tx.commit().await?;

        let mention = format!(
            "<a href=\"tg://user?id={}\">{}</a>",
            event.user,
            html(event.name)
        );
        let (item, reply) = match payload {
            "boost_buy" => (
                "🔥 Огненная смазка (49 ⭐️)".to_owned(),
                "🔥 Смазка нанесена. Следующие 24 часа кликаешь х2!",
            ),
            "curse_buy" => {
                self.global.fetch_sub(100_000, Ordering::Relaxed);
                let app = Arc::clone(self);
                let alert = format!(
                    "🚨 <b>ВНИМАНИЕ! ТОКСИЧНОСТЬ!</b> 🚨\nУжасный человек {mention} заплатил 500 ⭐️, чтобы отнять <b>100 000 кликов</b> у человечества!\n\n<i>Мы откатились в развитии...</i>"
                );
                tokio::spawn(async move {
                    if let Err(error) = app.broadcast_text(&alert).await {
                        eprintln!("Curse broadcast: {error:#}");
                    }
                });
                (
                    "🤬 Глобальное проклятие (500 ⭐️)".into(),
                    "🤬 Проклятие успешно наслано.",
                )
            }
            _ => (
                format!("🍕 Донат ({stars} ⭐️)"),
                "🎉 Спасибо за донат!\n🐈 <i>*звуки чавкающего кота*</i>",
            ),
        };
        let reply_result = self.reply(event, reply).await;
        self.log(&format!("💰 <b>НОВАЯ ПОКУПКА!</b>\nПользователь: {mention} (<code>{}</code>)\nТовар: <b>{item}</b>\nCharge ID: <code>{}</code>\n\n<i>Оформить возврат (скопируй и отправь):</i>\n<code>/refund {} {}</code>",
            event.user, html(charge), event.user, html(charge))).await;
        reply_result
    }

    pub async fn refund(&self, event: &Event<'_>, user: i64, charge: &str) -> Result<()> {
        match self
            .api
            .call(
                "refundStarPayment",
                json!({"user_id":user,"telegram_payment_charge_id":charge}),
            )
            .await
        {
            Ok(_) => {
                sqlx::query("UPDATE users SET last_charge_id = NULL, boost_until = 0 WHERE id = ? AND BINARY last_charge_id = ?")
                    .bind(user).bind(charge).execute(&self.pool).await?;
                self.reply(
                    event,
                    "✅ <b>Возврат успешен.</b> Звезды вернутся пользователю.",
                )
                .await?;
                let _ = self.api.message(user,"💸 Администратор оформил возврат вашей покупки. Звезды были зачислены обратно на ваш баланс Telegram.",None).await;
                Ok(())
            }
            Err(error) => {
                self.reply(
                    event,
                    &format!("❌ <b>Ошибка возврата:</b>\n{}", html(&error.to_string())),
                )
                .await
            }
        }
    }
}
