use anyhow::{Context, Result, bail};
use reqwest::{Client, Url, multipart};
use serde_json::{Value, json};
use std::{fmt, path::Path, time::Duration};

#[derive(Debug)]
pub struct ApiError {
    method: String,
    pub code: i64,
    retry_after: Option<u64>,
    description: String,
}

impl fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "Telegram {} failed ({}): {}",
            self.method, self.code, self.description
        )
    }
}

impl std::error::Error for ApiError {}

pub struct Telegram {
    client: Client,
    endpoint: Url,
}

impl Telegram {
    pub fn new(base: &str, token: &str) -> Result<Self> {
        let mut endpoint = Url::parse(base).context("invalid TELEGRAM_API_URL")?;
        if !matches!(endpoint.scheme(), "http" | "https") {
            bail!("TELEGRAM_API_URL must use HTTP(S)");
        }
        if token.is_empty()
            || !token
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b":_-".contains(&c))
        {
            bail!("invalid TELEGRAM_BOT_TOKEN");
        }
        endpoint
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid Telegram base URL"))?
            .pop_if_empty()
            .push(&format!("bot{token}"))
            .push("");
        Ok(Self {
            client: Client::builder()
                .timeout(std::time::Duration::from_secs(40))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            endpoint,
        })
    }

    async fn decode(method: &str, response: reqwest::Response) -> Result<Value> {
        let status = response.status();
        let envelope: Value = response
            .json()
            .await
            .map_err(|e| e.without_url())
            .with_context(|| format!("invalid Telegram response for {method} ({status})"))?;
        if !status.is_success() || envelope["ok"] != true {
            return Err(ApiError {
                method: method.to_owned(),
                code: envelope["error_code"]
                    .as_i64()
                    .unwrap_or(i64::from(status.as_u16())),
                retry_after: envelope["parameters"]["retry_after"].as_u64(),
                description: envelope["description"]
                    .as_str()
                    .unwrap_or("unknown error")
                    .to_owned(),
            }
            .into());
        }
        Ok(envelope["result"].clone())
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let endpoint = self.endpoint.join(method)?;
        for attempt in 0..=2 {
            let response = self
                .client
                .post(endpoint.clone())
                .json(&params)
                .send()
                .await
                .map_err(|e| e.without_url())
                .with_context(|| format!("Telegram {method}"))?;
            let result = Self::decode(method, response).await;
            if let Err(error) = &result
                && let Some(api) = error.downcast_ref::<ApiError>()
                && api.code == 429
                && attempt < 2
                && let Some(seconds @ 1..=10) = api.retry_after
            {
                tokio::time::sleep(Duration::from_secs(seconds)).await;
                continue;
            }
            return result;
        }
        unreachable!("the final attempt always returns")
    }

    pub async fn document(&self, chat: i64, archive: &Path) -> Result<()> {
        let form = multipart::Form::new()
            .text("chat_id", chat.to_string())
            .text("caption", "📦 Автоматический бекап YepClick")
            .file("document", archive)
            .await?;
        let response = self
            .client
            .post(self.endpoint.join("sendDocument")?)
            .multipart(form)
            .send()
            .await
            .map_err(|e| e.without_url())?;
        Self::decode("sendDocument", response).await?;
        Ok(())
    }

    pub async fn message(&self, chat: i64, text: &str, markup: Option<Value>) -> Result<Value> {
        let mut params = json!({"chat_id": chat, "text": text, "parse_mode":"HTML",
            "link_preview_options":{"is_disabled":true}});
        if let Some(markup) = markup {
            params["reply_markup"] = markup;
        }
        self.call("sendMessage", params).await
    }

    pub async fn answer(&self, id: &str, text: Option<&str>, alert: bool) -> Result<()> {
        let mut params = json!({"callback_query_id":id, "show_alert":alert});
        if let Some(text) = text {
            params["text"] = json!(text);
        }
        self.call("answerCallbackQuery", params).await?;
        Ok(())
    }
}

pub fn button(label: &str, data: &str) -> Value {
    json!({"text": label, "callback_data": data})
}

pub fn styled(label: &str, data: &str, style: &str) -> Value {
    json!({"text": label, "callback_data": data, "style":style})
}

pub fn keyboard(rows: Vec<Vec<Value>>) -> Value {
    json!({"inline_keyboard":rows})
}

pub fn html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
