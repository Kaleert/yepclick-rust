use crate::App;
use anyhow::{Context, Result, ensure};
use reqwest::Url;
use sqlx::ConnectOptions;
use std::{fs::File, io, sync::Arc, time::Duration};
use tokio::process::Command;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

pub async fn run(app: Arc<App>, database_url: String) {
    let Some(chat) = app.logs else {
        eprintln!("Scheduled backups require YEPCLICK_LOGS_CHAT_ID");
        return;
    };
    let mut interval = tokio::time::interval(Duration::from_secs(900));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        match backup(&app, chat, &database_url).await {
            Ok(()) => eprintln!("Scheduled database backup sent"),
            Err(error) => eprintln!("Backup: {error:#}"),
        }
    }
}

async fn backup(app: &App, chat: i64, database_url: &str) -> Result<()> {
    let options = sqlx::mysql::MySqlConnectOptions::from_url(&Url::parse(database_url)?)?;
    let database = options
        .get_database()
        .context("missing backup database name")?;
    ensure!(!database.starts_with('-'), "invalid backup database name");
    let temp = tempfile::tempdir()?;
    let dump = temp.path().join("database_backup.sql");
    let archive = temp.path().join("yepclick_backup.zip");
    let output = tokio::time::timeout(
        Duration::from_secs(120),
        Command::new("mariadb-dump")
            .kill_on_drop(true)
            .arg("--single-transaction")
            .arg("--result-file")
            .arg(&dump)
            .arg(format!("--host={}", options.get_host()))
            .arg(format!("--port={}", options.get_port()))
            .arg(format!("--user={}", options.get_username()))
            .env("MYSQL_PWD", password(database_url)?)
            .arg("--")
            .arg(database)
            .output(),
    )
    .await??;
    ensure!(
        output.status.success(),
        "mariadb-dump exited with {}",
        output.status
    );
    let zip_path = archive.clone();
    let temp = tokio::task::spawn_blocking(move || -> Result<tempfile::TempDir> {
        let mut zip = ZipWriter::new(File::create(zip_path)?);
        zip.start_file(
            "database_backup.sql",
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
        )?;
        io::copy(&mut File::open(dump)?, &mut zip)?;
        zip.finish()?;
        Ok(temp)
    })
    .await??;
    let result = app.api.document(chat, &archive).await;
    drop(temp);
    result
}

fn password(database_url: &str) -> Result<String> {
    // URL userinfo is percent-encoded. Decode it using the same URL query decoder.
    let url = Url::parse(database_url)?;
    let escaped = url
        .password()
        .unwrap_or("")
        .replace('+', "%2B")
        .replace('&', "%26");
    let mut params = Url::parse("http://localhost/")?;
    params.set_query(Some(&format!("password={escaped}")));
    Ok(params
        .query_pairs()
        .next()
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default())
}
