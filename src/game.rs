use crate::{
    App, Event, Ordering,
    db::{USER_FIELDS, User},
    html, now,
    telegram::{button, keyboard, styled},
};
use anyhow::Result;
use rand::prelude::IndexedRandom;
use serde_json::json;
use sqlx::Row;

const FOOTER: &str = "\n\n---\n<i>Powered by <a href=\"https://nyagram.kaleert.pro\">Nyagram</a>\nSponsored by <a href=\"https://t.me/vpnka_official_bot\">VPNKA</a></i>";
const FACTS: &[&str] = &[
    "Где-то в мире сейчас тоже нажимают на эту кнопку.",
    "Каждое нажатие расходует примерно 0.0001 калории.",
    "Если нажать кнопку 1 миллиард раз... счетчик покажет 1 миллиард.",
    "Кнопка не осуждает тебя. Но я — да.",
    "Ученые доказали, что нажатие этой кнопки не приносит пользы.",
    "Ты мог бы сейчас учить новый язык, но вместо этого ты здесь.",
    "Это просто красный круг на экране телефона. Одумайся.",
];

impl App {
    pub async fn user(
        &self,
        event: &Event<'_>,
        source: Option<&str>,
        inviter: Option<i64>,
    ) -> Result<(User, bool)> {
        let query = format!("SELECT {USER_FIELDS} FROM users WHERE id = ?");
        if let Some(row) = sqlx::query(&query)
            .bind(event.user)
            .fetch_optional(&self.pool)
            .await?
        {
            return Ok((User::read(row)?, false));
        }
        let created = sqlx::query("INSERT IGNORE INTO users (id, first_name, utm_source, invited_by, created_at, clicks, boost_until, referrals_count, title, hidden_from_top, total_donated_stars) VALUES (?, ?, ?, ?, NOW(6), 0, 0, 0, 'Новичок', FALSE, 0)")
            .bind(event.user).bind(event.name).bind(source).bind(inviter).execute(&self.pool).await?.rows_affected() == 1;
        let user = User::read(
            sqlx::query(&query)
                .bind(event.user)
                .fetch_one(&self.pool)
                .await?,
        )?;
        if created {
            let mut log = format!(
                "👤 <b>НОВЫЙ КЛИКЕР</b>\nID: <code>{}</code>\nИмя: {}\n",
                event.user,
                html(event.name)
            );
            if let Some(inviter) = inviter {
                log.push_str(&format!("Пришел от: <code>{inviter}</code>\n"));
            }
            if let Some(source) = source {
                log.push_str(&format!("Реклама (UTM): <b>{}</b>\n", html(source)));
            }
            self.log(&log).await;
        }
        Ok((user, created))
    }

    pub async fn start(&self, event: &Event<'_>, payload: Option<&str>) -> Result<()> {
        let payload = payload.unwrap_or_default();
        let source = payload
            .strip_prefix("utm_")
            .filter(|s| s.chars().count() <= 255);
        let inviter = payload
            .strip_prefix("ref_")
            .and_then(|i| i.parse::<i64>().ok())
            .filter(|id| *id != event.user);
        let (user, created) = self.user(event, source, inviter).await?;
        if let Some(inviter) = inviter.filter(|_| created) {
            let updated = sqlx::query("UPDATE users SET referrals_count = referrals_count + 1,
                title = CASE WHEN referrals_count >= 50 THEN 'Властелин Пустоты'
                WHEN referrals_count >= 10 THEN 'Предводитель секты' WHEN referrals_count >= 5 THEN 'Успешный спамер'
                ELSE 'Заразитель' END WHERE id = ?")
                .bind(inviter).execute(&self.pool).await?.rows_affected();
            if updated != 0 {
                let _ = self.api.message(inviter, "🎉 По твоей ссылке пришел новый деградант! Твой бесполезный титул обновлен.", None).await;
            }
        }
        let (greeting, tagline) = {
            let mut rng = rand::rng();
            let greeting = [
                "👋 Привет, ",
                "✌️ Салам, ",
                "🖖 Добро пожаловать в пустоту, ",
                "😎 Опять ты, ",
                "Aloha, ",
            ]
            .choose(&mut rng)
            .unwrap();
            let tagline = [
                "Бессмысленность, которая объединяет.",
                "Кликай. Не задавай вопросов.",
                "Симулятор отсутствия личной жизни.",
                "Нажал — ничего не произошло.",
                "Идеальное место, чтобы убить время.",
            ]
            .choose(&mut rng)
            .unwrap();
            (greeting, tagline)
        };
        let text = format!("{greeting}{}!\n{tagline}", html(&user.name));
        self.menu(event, &user, Some(&text)).await
    }

    async fn fact(&self, user: &User) -> String {
        let chance = rand::random_range(0..100);
        match chance {
            0..2 => return "🥳 <b>Поздравляем!</b>\nВы нашли редкую пасхалку.\nНичего не получите. Но теперь можете хвастаться.".into(),
            2..4 => return "🐈 Кот сервера смотрит на твои клики с тяжелым вздохом.".into(),
            4..24 => {
                if user.clicks > 5000 && rand::random_bool(0.5) { return format!("🔥 За всё время ты нажал кнопку <b>{} раз</b>. Мне за тебя страшно.", user.clicks); }
                if user.stars > 0 && rand::random_bool(0.5) { return format!("💸 Ты задонатил <b>{} звезд</b> в пустоту. Экономика в шоке.", user.stars); }
                if user.age_days > 7 { return format!("🛡 Вы с нами уже <b>{} дней</b>. И продолжаете кликать. Феноменально.", user.age_days); }
            }
            _ => {}
        }
        let mut last = self.last_facts.lock().await;
        let mut index = rand::random_range(0..FACTS.len());
        if let Some(&previous) = last.get(&user.id) {
            index = (previous + rand::random_range(1..FACTS.len())) % FACTS.len();
        }
        if last.len() >= 16_384 && !last.contains_key(&user.id) {
            last.clear();
        }
        last.insert(user.id, index);
        FACTS[index].into()
    }

    pub async fn menu(&self, event: &Event<'_>, user: &User, prefix: Option<&str>) -> Result<()> {
        let rank = if user.hidden {
            "<b>Скрыт админом (ЧИТЕР)</b>".into()
        } else {
            let rank: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) + 1 FROM users WHERE clicks > ? AND hidden_from_top = FALSE",
            )
            .bind(user.clicks)
            .fetch_one(&self.pool)
            .await?;
            format!("<b>#{rank}</b>")
        };
        let share = format!(
            "https://t.me/share/url?url=https://t.me/{}?start=ref_{}&text=Я%20нажал%20на%20бесполезную%20кнопку%20{}%20раз!%20А%20чего%20добился%20ты?",
            self.bot_name, user.id, user.clicks
        );
        let text = format!(
            "{}🔴 <b>ГЛОБАЛЬНАЯ КНОПКА</b>\n\n🌍 Общий счет: <b>{}</b>\n👤 Твой счет: <b>{}</b>\n🏆 Место в рейтинге: {rank}\n🎖 Титул: <b>{}</b>\n\n💡 <i>{}</i>{FOOTER}",
            prefix.map(|p| format!("{p}\n\n")).unwrap_or_default(),
            self.global.load(Ordering::Relaxed),
            user.clicks,
            html(&user.title),
            self.fact(user).await
        );
        self.show(
            event,
            &text,
            keyboard(vec![
                vec![button("🔴 НАЖАТЬ 🔴", "click")],
                vec![button("🎰 Казино Пустоты", "casino_menu")],
                vec![
                    button("💎 Магазин (Донат)", "shop"),
                    button("🏆 ТОП-10", "top"),
                ],
                vec![json!({"text":"🗣 Похвастаться","url":share})],
            ]),
        )
        .await
    }

    pub async fn top(&self, event: &Event<'_>) -> Result<()> {
        let rows = sqlx::query("SELECT first_name, clicks, title FROM users WHERE hidden_from_top = FALSE ORDER BY clicks DESC LIMIT 10")
            .fetch_all(&self.pool).await?;
        let mut text = "🏆 <b>ТОП-10 ЧЕЛОВЕЧЕСТВА ПО НАЖАТИЯМ</b>\n\n".to_owned();
        for (index, row) in rows.iter().enumerate() {
            let name = row
                .try_get::<Option<String>, _>("first_name")?
                .unwrap_or_default();
            let title = row
                .try_get::<Option<String>, _>("title")?
                .unwrap_or_default();
            let clicks: i64 = row.try_get("clicks")?;
            text.push_str(&format!(
                "{}. {} — <b>{clicks}</b> <i>({})</i>\n",
                index + 1,
                html(&name),
                html(&title)
            ));
        }
        text.push_str("\n<i>Эти люди потратили свое время абсолютно впустую. Гордитесь ими.</i>");
        self.show(
            event,
            &text,
            keyboard(vec![vec![button("🔙 Назад", "back_to_main")]]),
        )
        .await
    }

    pub async fn click(&self, event: &Event<'_>) -> Result<String> {
        let (mut user, _) = self.user(event, None, None).await?;
        let multiplier = if user.boost_until > now() { 2 } else { 1 };
        let (amount, text) = match rand::random_range(0..100) {
            0 => (-100, "ОЙ. Кнопка ударила током. -100".into()),
            2 => (50, "КРИТИЧЕСКОЕ НАЖАТИЕ! +50".into()),
            _ => (multiplier, format!("+{multiplier}")),
        };
        sqlx::query("UPDATE users SET clicks = GREATEST(0, clicks + ?) WHERE id = ?")
            .bind(amount)
            .bind(event.user)
            .execute(&self.pool)
            .await?;
        user.clicks = user.clicks.saturating_add(amount).max(0);
        self.global.fetch_add(amount, Ordering::Relaxed);
        self.menu(event, &user, None).await?;
        Ok(text)
    }

    pub async fn casino_menu(&self, event: &Event<'_>) -> Result<()> {
        self.show(event, "🎰 <b>Казино пустоты</b>\n\nВыбери ставку. Ты наверняка проиграешь свои драгоценные клики.",
            keyboard(vec![vec![button("🎲 100","casino:100"),button("🎲 1000","casino:1000")],
                vec![styled("🚨 АЛЛ-ИН (ВСЁ)","casino:all","danger")],
                vec![button("🔙 Уйти от греха","back_to_main")]])).await
    }

    pub async fn casino(&self, event: &Event<'_>, value: &str) -> Result<(Option<String>, bool)> {
        let (user, _) = self.user(event, None, None).await?;
        let bet = if value == "all" {
            user.clicks
        } else {
            value.parse().unwrap_or(0)
        };
        if bet <= 0 || bet > user.clicks {
            return Ok((
                Some("❌ У тебя нет столько кликов! Иди нажимай кнопку.".into()),
                true,
            ));
        }
        let symbols = ["🍒", "🍋", "🔔", "💎", "💀"];
        let [a, b, c] = std::array::from_fn(|_| symbols[rand::random_range(0..symbols.len())]);
        let remaining = user.clicks - bet;
        let (balance, result) = if a == b && b == c {
            match a {
                "💀" => (0, "ПРОКЛЯТИЕ! Твой баланс полностью обнулен."),
                "💎" => (
                    remaining.saturating_add(bet.saturating_mul(10)),
                    "ДЖЕКПОТ!!! x10!",
                ),
                _ => (
                    remaining.saturating_add(bet.saturating_mul(3)),
                    "ТРИ В РЯД! x3!",
                ),
            }
        } else if a == b || b == c || a == c {
            (
                remaining.saturating_add(bet.saturating_add(bet / 2)),
                "Два совпадения. x1.5",
            )
        } else {
            (remaining, "Лудоман, ты всё слил.")
        };
        sqlx::query("UPDATE users SET clicks = ? WHERE id = ?")
            .bind(balance)
            .bind(event.user)
            .execute(&self.pool)
            .await?;
        self.show(event, &format!("🎰 <b>СЛОТЫ:</b>\n\n[ {a} | {b} | {c} ]\n\n{result}\n\n👤 Твой счет: <b>{balance}</b>"),
            keyboard(vec![vec![button(&format!("🔄 Крутить ещё ({value})"), &format!("casino:{value}"))],
                vec![button("Изменить ставку","casino_menu")],vec![button("🔙 Сбежать","back_to_main")]])).await?;
        Ok((None, false))
    }
}
