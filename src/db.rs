use anyhow::Result;
use sqlx::{MySqlPool, Row, mysql::MySqlRow};

pub const USERS: &str = "CREATE TABLE IF NOT EXISTS users (
    id BIGINT PRIMARY KEY, first_name VARCHAR(255), clicks BIGINT NOT NULL DEFAULT 0,
    boost_until BIGINT NOT NULL DEFAULT 0, referrals_count INT NOT NULL DEFAULT 0,
    title VARCHAR(255) DEFAULT 'Новичок', hidden_from_top BOOLEAN NOT NULL DEFAULT FALSE,
    last_charge_id VARCHAR(255), utm_source VARCHAR(255),
    total_donated_stars BIGINT NOT NULL DEFAULT 0, created_at DATETIME(6), invited_by BIGINT
) CHARACTER SET utf8mb4";
pub const SOURCES: &str = "CREATE TABLE IF NOT EXISTS utm_sources (
    id VARCHAR(255) PRIMARY KEY
) CHARACTER SET utf8mb4";
pub const PAYMENTS: &str = "CREATE TABLE IF NOT EXISTS yepclick_processed_payments (
    charge_id VARBINARY(255) PRIMARY KEY
)";

#[derive(Debug)]
pub struct User {
    pub id: i64,
    pub name: String,
    pub clicks: i64,
    pub boost_until: i64,
    pub title: String,
    pub hidden: bool,
    pub stars: i64,
    pub age_days: i64,
}

impl User {
    pub fn read(row: MySqlRow) -> Result<Self> {
        Ok(Self {
            id: row.try_get("id")?,
            name: row
                .try_get::<Option<String>, _>("first_name")?
                .unwrap_or_default(),
            clicks: row.try_get("clicks")?,
            boost_until: row.try_get("boost_until")?,
            title: row
                .try_get::<Option<String>, _>("title")?
                .unwrap_or_else(|| "Новичок".into()),
            hidden: row.try_get("hidden_from_top")?,
            stars: row.try_get("total_donated_stars")?,
            age_days: row.try_get("age_days")?,
        })
    }
}

pub const USER_FIELDS: &str = "id, first_name, clicks, boost_until, title, hidden_from_top,
    total_donated_stars, COALESCE(TIMESTAMPDIFF(DAY, created_at, NOW()), 0) AS age_days";

pub async fn init(pool: &MySqlPool) -> Result<i64> {
    for ddl in [USERS, SOURCES, PAYMENTS] {
        sqlx::query(ddl).execute(pool).await?;
    }
    Ok(
        sqlx::query_scalar("SELECT CAST(COALESCE(SUM(clicks),0) AS SIGNED) FROM users")
            .fetch_one(pool)
            .await?,
    )
}
