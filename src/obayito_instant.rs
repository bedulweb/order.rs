//! Batch and on-demand WhatsApp cards for the configured Obayito account.

use crate::batch::{URGENT_KEYWORDS, WIB_OFFSET_SECS};
use crate::error::{Error, Result};
use crate::notify::{load_notify_order, load_notify_order_on, send_instant_orders};
use crate::wazapin::{WazapinClient, WazapinConfig};
use chrono::{FixedOffset, Utc};
use sqlx::PgPool;

const MAX_CARD_ORDERS: i64 = 50;

pub(crate) fn carrier_patterns() -> Vec<String> {
    URGENT_KEYWORDS
        .iter()
        .map(|word| format!("%{word}%"))
        .collect()
}

pub(crate) async fn send_pending(
    pool: &PgPool,
    account_id: i64,
    cfg: &WazapinConfig,
) -> Result<()> {
    if !cfg.group_jid.ends_with("@g.us") {
        return Err(Error::Config(
            "WAZAPIN_GROUP_JID must be a WhatsApp group JID".into(),
        ));
    }

    let mut tx = pool.begin().await?;
    let events: Vec<(i64, i64)> = sqlx::query_as(
        r#"
        SELECT n.id, o.id
        FROM notification_outbox n
        JOIN orders o ON o.id = n.order_id AND o.account_id = n.account_id
        WHERE n.status = 'pending' AND n.available_at <= now()
          AND n.event_type = 'order.created' AND n.account_id = $1
          AND LOWER(CONCAT_WS(' ', o.buyer_shipping_carrier, o.shipment_provider,
                              o.shipping_carrier_name)) LIKE ANY($2)
        ORDER BY n.id
        LIMIT $3
        FOR UPDATE OF n SKIP LOCKED
        "#,
    )
    .bind(account_id)
    .bind(carrier_patterns())
    .bind(MAX_CARD_ORDERS)
    .fetch_all(&mut *tx)
    .await?;

    let mut orders = Vec::new();
    let mut processed = Vec::new();
    for (event_id, order_id) in events {
        let order = load_notify_order_on(&mut tx, order_id).await?;
        if order.is_urgent == Some(true)
            && matches!(
                order.state.as_deref(),
                Some("new" | "processing" | "pickup")
            )
        {
            orders.push(order);
        }
        processed.push(event_id);
    }

    if !orders.is_empty() {
        let client = WazapinClient::new(cfg.clone())?;
        send_instant_orders(&client, orders).await?;
    }
    if !processed.is_empty() {
        sqlx::query(
            r#"
            UPDATE notification_outbox
            SET status = 'sent', sent_at = now(), attempts = attempts + 1
            WHERE id = ANY($1)
            "#,
        )
        .bind(&processed)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn send_today(
    pool: &PgPool,
    account_code: &str,
    cfg: WazapinConfig,
) -> Result<()> {
    let account = crate::accounts::get_account_by_code(pool, account_code)
        .await?
        .ok_or_else(|| Error::Config(format!("unknown Obayito account code: {account_code}")))?;
    let wib = FixedOffset::east_opt(WIB_OFFSET_SECS).expect("WIB offset");
    let day_start = Utc::now()
        .with_timezone(&wib)
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .expect("valid midnight")
        .and_local_timezone(wib)
        .single()
        .expect("WIB has no DST")
        .with_timezone(&Utc);
    let ids: Vec<i64> = sqlx::query_scalar(
        r#"
        SELECT id
        FROM orders
        WHERE account_id = $1 AND state IN ('new', 'processing', 'pickup')
          AND COALESCE(ordered_at, first_seen_at) >= $2
          AND LOWER(CONCAT_WS(' ', buyer_shipping_carrier, shipment_provider,
                              shipping_carrier_name)) LIKE ANY($3)
        ORDER BY ordered_at DESC NULLS LAST, id DESC
        LIMIT $4
        "#,
    )
    .bind(account.id)
    .bind(day_start)
    .bind(carrier_patterns())
    .bind(MAX_CARD_ORDERS)
    .fetch_all(pool)
    .await?;

    let mut orders = Vec::new();
    for id in ids {
        orders.push(load_notify_order(pool, id).await?);
    }

    let client = WazapinClient::new(cfg)?;
    if orders.is_empty() {
        client
            .send_text("Tidak ada pesanan instant menunggu 😊")
            .await?;
    } else {
        send_instant_orders(&client, orders).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        http::StatusCode,
        routing::{get, post},
        Json, Router,
    };
    use serde_json::{json, Value};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    #[tokio::test]
    #[ignore = "requires a local Postgres via ORDER_RS_TEST_DATABASE_URL"]
    async fn batch_is_account_scoped_and_retries_failed_delivery() -> anyhow::Result<()> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&std::env::var("ORDER_RS_TEST_DATABASE_URL")?)
            .await?;
        sqlx::raw_sql(
            r#"
            CREATE TEMP TABLE orders (
                id bigint, account_id bigint, platform_order_id text DEFAULT 'TEST001', platform text DEFAULT 'Shopee',
                buyer_shipping_carrier text, shipment_provider text, shipping_carrier_name text,
                ordered_at timestamptz, state text, buyer_message text
            );
            CREATE TEMP TABLE order_items (
                order_id bigint, line_no integer, sku text, variant_attr text, item_name text,
                image_url text, payload jsonb, quantity integer
            );
            CREATE TEMP TABLE product_catalog (art text, name text);
            CREATE TEMP TABLE notification_outbox (
                id bigint, account_id bigint, order_id bigint, event_type text DEFAULT 'order.created',
                status text DEFAULT 'pending', available_at timestamptz DEFAULT now(),
                sent_at timestamptz, attempts integer DEFAULT 0, platform_order_id text,
                payload jsonb DEFAULT '{}'::jsonb, created_at timestamptz DEFAULT now()
            );
            INSERT INTO orders (id, account_id, buyer_shipping_carrier, state) VALUES
                (201, 1, 'SPX Instant', 'new'),
                (202, 2, 'Grab', 'new'),
                (203, 1, 'GoSend', 'canceled');
            INSERT INTO orders (id, account_id, state)
            SELECT id, 1, 'new' FROM generate_series(1, 200) AS id;
            INSERT INTO notification_outbox (id, account_id, order_id)
            SELECT id, account_id, id FROM orders;
            "#,
        )
        .execute(&pool)
        .await?;

        let fail_send = Arc::new(AtomicBool::new(true));
        let fail = fail_send.clone();
        let (received, mut messages) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new()
            .route(
                "/v1/channels/test/status",
                get(|| async { Json(json!({"connected": true, "logged_in": true})) }),
            )
            .route(
                "/v1/messages/uploads/image",
                post(|| async { Json(json!({"media_url": "https://example.test/card.png"})) }),
            )
            .route(
                "/v1/messages",
                post(move |Json(payload): Json<Value>| async move {
                    if fail.load(Ordering::SeqCst) {
                        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
                    }
                    received.send(payload).unwrap();
                    (StatusCode::OK, Json(json!({"id": "sent"})))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let cfg = WazapinConfig {
            base_url,
            api_key: "test-key".into(),
            channel_id: "test".into(),
            group_jid: "123@g.us".into(),
            org_slug: None,
            notify_instant: true,
            notify_cancel: false,
            notify_batch: false,
            mention_all: false,
        };

        assert!(send_pending(&pool, 1, &cfg).await.is_err());
        let sent: i64 =
            sqlx::query_scalar("SELECT count(*) FROM notification_outbox WHERE status = 'sent'")
                .fetch_one(&pool)
                .await?;
        assert_eq!(sent, 0);

        fail_send.store(false, Ordering::SeqCst);
        send_pending(&pool, 1, &cfg).await?;
        send_pending(&pool, 1, &cfg).await?;
        let card = messages.try_recv()?;
        assert_eq!(card["to"], "123@g.us");
        assert_eq!(card["type"], "image");
        assert!(card["content"]["caption"]
            .as_str()
            .unwrap()
            .contains("1 pesanan"));
        assert!(messages.try_recv().is_err());

        let sent: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM notification_outbox WHERE status = 'sent' ORDER BY id",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(sent, [201, 203]);
        let regular = crate::store::claim_pending_outbox(&pool, 1, true, 100).await?;
        assert_eq!(regular.len(), 100);
        assert!(regular.iter().all(|event| event.id <= 200));
        server.abort();
        Ok(())
    }
}
