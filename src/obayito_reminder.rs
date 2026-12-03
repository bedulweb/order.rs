//! One persistent reminder per open Obayito instant order with a known ship-by deadline.
//!
//! BigSeller encodes its timestamps as WIB wall-clock time read as UTC, so a stored
//! `ship_by_at` is 7 hours after the marketplace's real deadline. Verified on production
//! against Satulo on 2026-12-03: Shopee `ship_by_date` and TikTok `rts_sla_time` both equal
//! `ship_by_at - 7h`. [`TRUE_SHIP_BY`] undoes that shift.

use crate::{
    batch::format_wib,
    error::{Error, Result},
    obayito_instant::carrier_patterns,
    wazapin::{WazapinClient, WazapinConfig},
};
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use std::time::Duration;
use tokio::task::{JoinHandle, JoinSet};

pub(crate) fn start(
    pool: PgPool,
    account_id: i64,
    wazapin: Option<&WazapinConfig>,
) -> Result<Option<JoinHandle<()>>> {
    if !std::env::var("WAZAPIN_NOTIFY_DEADLINE")
        .is_ok_and(|enabled| enabled.eq_ignore_ascii_case("true"))
    {
        return Ok(None);
    }

    let cfg = wazapin
        .filter(|cfg| cfg.group_jid.ends_with("@g.us"))
        .ok_or_else(|| {
            Error::Config("deadline reminders require a Wazapin WhatsApp group".into())
        })?;
    let client = WazapinClient::new(cfg.clone())?;
    Ok(Some(tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if let Err(error) = scan(&pool, account_id, &client).await {
                tracing::warn!(%error, "Obayito deadline reminder scan failed");
            }
        }
    })))
}

/// The marketplace's real ship-by deadline for an `orders` row aliased `o`.
const TRUE_SHIP_BY: &str = "(o.ship_by_at - interval '7 hours')";

#[derive(sqlx::FromRow)]
struct Reminder {
    order_id: i64,
    platform_order_id: String,
    ship_by: DateTime<Utc>,
    attempt: i32,
    message_id: Option<String>,
}

async fn scan(pool: &PgPool, account_id: i64, client: &WazapinClient) -> Result<()> {
    let sql = format!(
        r#"
        SELECT o.id AS order_id, o.platform_order_id, {TRUE_SHIP_BY} AS ship_by,
               COALESCE(r.attempt, 0) AS attempt, r.message_id
        FROM orders o
        LEFT JOIN obayito_deadline_reminders r ON r.order_id = o.id
        WHERE o.account_id = $1 AND o.state IN ('new', 'processing', 'pickup')
          AND LOWER(CONCAT_WS(' ', o.buyer_shipping_carrier, o.shipment_provider,
                              o.shipping_carrier_name)) LIKE ANY($2)
          AND {TRUE_SHIP_BY} <= now() + interval '15 minutes'
          AND r.sent_at IS NULL AND COALESCE(r.retry_at, now()) <= now()
        ORDER BY r.retry_at NULLS FIRST, o.ship_by_at, o.id
        LIMIT 100
        "#
    );
    let due: Vec<Reminder> = sqlx::query_as(&sql)
        .bind(account_id)
        .bind(carrier_patterns())
        .fetch_all(pool)
        .await?;

    let mut tasks = JoinSet::new();
    for reminder in due {
        let pool = pool.clone();
        let client = client.clone();
        tasks.spawn(async move {
            if let Err(error) = deliver(&pool, &client, &reminder).await {
                tracing::warn!(%error, order_id = reminder.order_id, "Obayito deadline reminder failed; will retry");
                if let Err(error) = defer_retry(&pool, &reminder).await {
                    tracing::warn!(%error, order_id = reminder.order_id, "could not defer Obayito deadline reminder");
                }
            }
        });
        if tasks.len() >= 8 {
            if let Some(Err(error)) = tasks.join_next().await {
                tracing::warn!(%error, "Obayito deadline reminder task failed");
            }
        }
    }
    while let Some(result) = tasks.join_next().await {
        if let Err(error) = result {
            tracing::warn!(%error, "Obayito deadline reminder task failed");
        }
    }
    Ok(())
}

async fn deliver(pool: &PgPool, client: &WazapinClient, reminder: &Reminder) -> Result<()> {
    let (message_id, status) = if let Some(id) = &reminder.message_id {
        let status = client.message_status(id).await?;
        (id.clone(), status)
    } else {
        let now = Utc::now();
        let deadline = format_wib(reminder.ship_by);
        let note = if reminder.ship_by <= now {
            format!("Batas kirim sudah lewat ({deadline}). Cek status pesanan.")
        } else {
            let minutes = ((reminder.ship_by - now).num_milliseconds() + 59_999) / 60_000;
            format!("Batas kirim dalam {minutes} menit ({deadline}).")
        };
        let text = format!(
            "Pengingat pesanan instan {}\n{note}",
            reminder.platform_order_id
        );
        let key = format!(
            "obayito-deadline-{}-{}",
            reminder.order_id, reminder.attempt
        );
        let response = client.send_text_with_key(&text, Some(&key)).await?;
        (response.id, response.status)
    };
    let confirmed = matches!(status.as_str(), "sent" | "delivered" | "read");
    let failed = status == "failed";

    sqlx::query(
        r#"
        INSERT INTO obayito_deadline_reminders (order_id, attempt, message_id, retry_at, sent_at)
        VALUES ($1, $2, $3, now() + interval '1 minute', CASE WHEN $4 THEN now() END)
        ON CONFLICT (order_id) DO UPDATE SET
            attempt = EXCLUDED.attempt, message_id = EXCLUDED.message_id,
            retry_at = EXCLUDED.retry_at, sent_at = EXCLUDED.sent_at
        WHERE obayito_deadline_reminders.attempt = $5
          AND obayito_deadline_reminders.sent_at IS NULL
        "#,
    )
    .bind(reminder.order_id)
    .bind(reminder.attempt + i32::from(failed))
    .bind((!failed).then_some(message_id))
    .bind(confirmed)
    .bind(reminder.attempt)
    .execute(pool)
    .await?;
    Ok(())
}

async fn defer_retry(pool: &PgPool, reminder: &Reminder) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO obayito_deadline_reminders (order_id, retry_at)
        VALUES ($1, now() + interval '1 minute')
        ON CONFLICT (order_id) DO UPDATE SET retry_at = EXCLUDED.retry_at
        WHERE obayito_deadline_reminders.attempt = $2
          AND obayito_deadline_reminders.sent_at IS NULL
        "#,
    )
    .bind(reminder.order_id)
    .bind(reminder.attempt)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::Path,
        http::HeaderMap,
        routing::{get, post},
        Json, Router,
    };
    use serde_json::{json, Value};

    #[tokio::test]
    #[ignore = "requires a local Postgres via ORDER_RS_TEST_DATABASE_URL"]
    async fn reminds_only_due_open_instant_orders_and_retries_failed_messages() -> anyhow::Result<()>
    {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&std::env::var("ORDER_RS_TEST_DATABASE_URL")?)
            .await?;
        sqlx::raw_sql(
            r#"
            CREATE TEMP TABLE orders (
                id bigint PRIMARY KEY, account_id bigint, platform_order_id text,
                state text, buyer_shipping_carrier text, shipment_provider text,
                shipping_carrier_name text, ship_by_at timestamptz
            );
            CREATE TEMP TABLE obayito_deadline_reminders (
                order_id bigint PRIMARY KEY, attempt integer DEFAULT 0 NOT NULL,
                message_id text, retry_at timestamptz DEFAULT now() NOT NULL, sent_at timestamptz
            );
            INSERT INTO orders VALUES
                (1, 1, 'TEST-SOON', 'new', 'GoSend', NULL, NULL, now() + interval '7 hours 12 minutes'),
                (2, 1, 'TEST-LATE', 'processing', 'Grab', NULL, NULL, now() + interval '6 hours 57 minutes'),
                (3, 2, 'TEST-OTHER', 'new', 'GoSend', NULL, NULL, now() + interval '7 hours'),
                (4, 1, 'TEST-REGULAR', 'new', 'Regular', NULL, NULL, now() + interval '7 hours'),
                (5, 1, 'TEST-CANCELED', 'canceled', 'GoSend', NULL, NULL, now() + interval '7 hours'),
                (6, 1, 'TEST-FUTURE', 'new', 'GoSend', NULL, NULL, now() + interval '7 hours 30 minutes'),
                (7, 1, 'TEST-MISSING', 'new', 'GoSend', NULL, NULL, NULL);
            "#,
        )
        .execute(&pool)
        .await?;

        let (posted, mut messages) = tokio::sync::mpsc::unbounded_channel();
        let app =
            Router::new()
                .route(
                    "/v1/messages",
                    post(move |headers: HeaderMap, Json(body): Json<Value>| {
                        let posted = posted.clone();
                        async move {
                            let key = headers["Idempotency-Key"].to_str().unwrap().to_string();
                            posted.send((key.clone(), body)).unwrap();
                            let status = if key == "obayito-deadline-1-0" {
                                "queued"
                            } else {
                                "sent"
                            };
                            Json(json!({"id": key, "status": status}))
                        }
                    }),
                )
                .route(
                    "/v1/messages/{id}",
                    get(|Path(id): Path<String>| async move {
                        Json(json!({"id": id, "status": "failed"}))
                    }),
                );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let client = WazapinClient::new(WazapinConfig {
            base_url,
            api_key: "test".into(),
            channel_id: "test".into(),
            group_jid: "123@g.us".into(),
            org_slug: None,
            notify_instant: false,
            notify_cancel: false,
            notify_batch: false,
            mention_all: false,
        })?;

        for _ in 0..4 {
            scan(&pool, 1, &client).await?;
            sqlx::query("UPDATE obayito_deadline_reminders SET retry_at = now()")
                .execute(&pool)
                .await?;
        }

        let sent: Vec<i64> = sqlx::query_scalar(
            "SELECT order_id FROM obayito_deadline_reminders WHERE sent_at IS NOT NULL ORDER BY order_id",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(sent, [1, 2]);
        let mut requests = Vec::new();
        while let Ok((key, body)) = messages.try_recv() {
            assert_eq!(body["to"], "123@g.us");
            if key == "obayito-deadline-2-0" {
                assert!(body["content"]["body"]
                    .as_str()
                    .unwrap()
                    .contains("sudah lewat"));
            }
            if key == "obayito-deadline-1-0" {
                assert!(body["content"]["body"]
                    .as_str()
                    .unwrap()
                    .contains("dalam 12 menit"));
            }
            requests.push(key);
        }
        requests.sort();
        assert_eq!(
            requests,
            [
                "obayito-deadline-1-0",
                "obayito-deadline-1-1",
                "obayito-deadline-2-0"
            ]
        );
        server.abort();
        Ok(())
    }
}
