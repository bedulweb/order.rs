# order.rs

Rust service that syncs [BigSeller](https://www.bigseller.com) orders into PostgreSQL (Neon) and exposes a small internal HTTP API for consumers (for example a loyalty app).

BigSeller is only contacted by the **worker**. The HTTP API reads Postgres only.

## Architecture

```text
BigSeller REST
      |
      v
 orders worker  ----UPSERT---->  Neon Postgres
                                      |
                                      v
                               orders serve (HTTP)
                                      |
                                      v
                               internal consumers
```

| Process | Command | Role |
|---------|---------|------|
| Worker | `orders worker` | Login/session, pull `pageList`, upsert rows, outbox / optional webhook |
| API | `orders serve` | Lookup, events, cancel report (Postgres only) |
| One-shot | `orders sync` | Manual cache fill |
| Health | `orders doctor` | Env, DB, session, `isLogin` |

Multi-account: one Neon database; tenant slug is `bs_accounts.code` (`BS_ACCOUNT_CODE`, default `default`). Orders store `account_id`.

## Repository layout

```text
src/
  main.rs       CLI
  api.rs        HTTP (axum)
  sync.rs       worker + pageList pull
  store.rs      SQL upsert / reads
  map.rs        JSON row -> columns
  accounts.rs   bs_accounts / bs_sessions
  orders.rs     BigSeller client
  auth.rs       captcha login
  ocr.rs        ONNX CTC captcha
  ...
docs/
  public-api.md     HTTP contract
  secrets.md        credentials (.env)
  sql/              Postgres migrations
scripts/
  fetch-model.sh
```

## Prerequisites

- Rust 1.75+
- PostgreSQL (Neon URL)
- OCR model: `models/common_old.onnx` (see `scripts/fetch-model.sh`)
- Local **`.env`** (gitignored) — see [.env.example](.env.example) and [docs/secrets.md](docs/secrets.md)

## Setup

```bash
git clone https://github.com/bedulweb/order.rs.git
cd order.rs

./scripts/fetch-model.sh
cp .env.example .env
# fill BS_ACCOUNT, BS_PASSWORD, DATABASE_URL, API_TOKEN

# apply SQL once (Neon)
psql "$DATABASE_URL" -f docs/sql/001_init.sql
psql "$DATABASE_URL" -f docs/sql/002_helpers.sql
psql "$DATABASE_URL" -f docs/sql/003_outbox_and_indexes.sql
psql "$DATABASE_URL" -f docs/sql/004_account_code.sql
psql "$DATABASE_URL" -f docs/sql/005_batches.sql

cargo build --release

# Ops web UI (optional local)
cd web && npm ci && npm run build
# deploy dist to /var/www/orders-ui (see deploy/nginx-rs.obayito.com.conf)
```

## Usage

```bash
./target/release/orders doctor
./target/release/orders login
./target/release/orders sync --status new
./target/release/orders sync --status cancel
./target/release/orders sync --status all
# full historical backfill (completed/shipped/canceled/… → Postgres)
./target/release/orders sync --status history

# long-running (two processes)
./target/release/orders worker
./target/release/orders serve

# debug against BigSeller
./target/release/orders list --status new
./target/release/orders counts
./target/release/orders status

# screenshot → marketplace order id (ocrs; models cached in ~/.cache/ocrs)
./target/release/orders extract-order-id path/to/shopee.jpeg
# captcha debug only (ddddocr ONNX — not for screenshots)
./target/release/orders ocr path/to/captcha.png
```

## HTTP API (summary)

Base (local): `http://127.0.0.1:8080` (`API_BIND`).
Public (nginx): `https://rs.obayito.com` — see [`deploy/`](deploy/) (`setup-rs.obayito.com.sh`).
Auth: `Authorization: Bearer <API_TOKEN>` or `X-Api-Key: <API_TOKEN>`.

| Method | Path | Description |
|--------|------|-------------|
| GET | `/health` | Liveness + DB ping |
| GET | `/v1/sync/status` | Recent sync runs, order count |
| GET | `/v1/orders/by-platform-id/{id}` | Lookup by marketplace order id |
| **POST** | **`/v1/app/lookup/text`** | App: nomor pesanan (JSON) |
| **POST** | **`/v1/app/lookup/photo`** | App: upload screenshot → OCR → lookup |
| GET | `/v1/orders/events` | Outbox cursor (`?since=&limit=`) |
| GET | `/v1/reports/in-cancel/daily` | Daily cancel + print summary |
| GET | `/v1/batches/backlog` | Ops: eligible pick backlog + urgent flags |
| POST | `/v1/batches` | Ops: `{ "session": "morning"\|"afternoon"\|"urgent" }` → batch + PDF |
| GET | `/v1/batches?date=YYYY-MM-DD` | Ops: list batches for a WIB day |
| GET | `/v1/batches/{id}` | Ops: batch detail + members |
| GET | `/v1/batches/{id}/pdf` | Ops: `application/pdf` reprint |

Auth: `Authorization: Bearer <API_TOKEN>` or `X-Api-Key: <API_TOKEN>`.

Public site: SPA on `/` (ops UI), API on `/v1/*` and `/health` — see [`deploy/nginx-rs.obayito.com.conf`](deploy/nginx-rs.obayito.com.conf).

### App lookup (text)

```bash
curl -sS -X POST https://rs.obayito.com/v1/app/lookup/text \
  -H "Authorization: Bearer $API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"platformOrderId":"260715PS7HRGC0"}'
```

### App lookup (photo)

```bash
curl -sS -X POST https://rs.obayito.com/v1/app/lookup/photo \
  -H "Authorization: Bearer $API_TOKEN" \
  -F "image=@/path/to/screenshot.jpeg"
```

**Found** (`found: true`): `order` includes `items` (what they bought), amounts, platform, state.
**Not found** (`found: false`, HTTP 200):

```json
{
  "ok": true,
  "found": false,
  "message": "Maaf nomor pesanan tidak ditemukan harap periksa kembali."
}
```

Show `message` as-is in the app UI.

## Worker behaviour

- Every `SYNC_NEW_INTERVAL_SECS` (default 60): pull `status=new`, upsert, enqueue `order.created` on first see.
- **Working hours** (`WORK_HOUR_START`/`WORK_HOUR_END`, default `07:50`/`17:00` WIB): urgent/instant `order.created` notifications are only delivered inside the window. Events arriving outside it are deferred in the outbox (`available_at` pushed to the next work start) and sent automatically when the window opens — so the ops group isn't pinged overnight.
- **Sync only during work hours**: the worker's BigSeller polling (new orders, reconcile, packed buckets, outbox drain) only runs inside `WORK_HOUR_START`–`WORK_HOUR_END`; overnight the worker sleeps for BigSeller. Daily scheduled jobs (batch pagi, rekap sore, cancel printed) and the evening cancel sync still run on their own WIB schedule.
- **Scheduled jobs** (once per WIB day, on the worker tick):
  - `BATCH_PAGI_HOUR` / `BATCH_SIANG_HOUR`: claim the backlog into a batch and render the **2-up Summary List PDF**. When `AUTO_PRINT=false` (default), the worker does not email the printer or mark orders printed; the batch PDF can still be sent to the WhatsApp group and printed manually. Set `AUTO_PRINT=true` only to enable scheduled printer email + automatic BigSeller printed marking.
  - `REKAP_HOUR` (default `17:00`): send the daily infographic PNG to the WhatsApp group.
  - Cancel printed: hari-ini cancel (ordered_at WIB) whose Summary List was already printed → cancel card to the WhatsApp group, right after the cancel sync window.
- After each successful new pass: reconcile stale state — rows still `state=new` whose `synced_at` fell behind (i.e. absent from the bucket) are looked up via all-order search and healed to their true state (shipped/completed/canceled). Newest-stale first, paced ~1.2s between searches, capped per cycle by `RECONCILE_CAP` (default 15; raise temporarily to drain a backlog faster), so the DB converges to BigSeller's truth without pulling large buckets.
- Once per local day at `CANCEL_HOUR_LOCAL`:`CANCEL_MINUTE_LOCAL` (default 17:00): pull cancel-related buckets.
- On BigSeller auth expiry (code `2001`): auto re-login when `AUTO_RELOGIN=true`.
- Optional: POST outbox events to `WA_WEBHOOK_URL`.

### Pesanan instan Obayito ke WhatsApp

Isi `BS_ACCOUNT_CODE` dengan kode akun BigSeller Obayito di worker dan API
(default `default`), lalu isi `WAZAPIN_API_KEY`, `WAZAPIN_CHANNEL_ID`, dan
`WAZAPIN_GROUP_JID` untuk satu grup internal. Aktifkan `WAZAPIN_NOTIFY_INSTANT=true`.
Worker mengirim kartu gabungan untuk pesanan instan terbuka setiap
`INSTANT_BATCH_INTERVAL_MIN` selama jam kerja yang dikonfigurasi.

Untuk perintah `instant` dari grup, daftarkan event Wazapin `message.group`
ke `POST /v1/wazapin/webhook` dan set `WAZAPIN_WEBHOOK_SECRET` di proses API.
Perintah ini menampilkan pesanan instan terbuka sejak tengah malam WIB.

Untuk pengingat batas kirim, jalankan migrasi `docs/sql/009_obayito_deadline_reminders.sql`
dan set `WAZAPIN_NOTIFY_DEADLINE=true` pada worker. Worker memeriksa tiap menit
dan mengirim satu pengingat per pesanan instan yang masih terbuka, mulai 15
menit sebelum `ship_by_at`. Pesanan yang belum selesai dan tenggatnya terlewat
saat worker sedang mati tetap diperiksa setelah worker hidup kembali.


## Notes

- CI runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test`.
- Captcha rate limits apply; space out logins.
- **Two OCR stacks:** captcha login uses `models/common_old.onnx` (`orders ocr` / login); screenshot order ids use Rust **ocrs** (`orders extract-order-id`, models in `~/.cache/ocrs`).
- Session file (`.session.json`) is local only; also mirrored to `bs_sessions` when DB is configured.
- Money fields are stored as `numeric`; timestamps as `timestamptz`.
- Do not commit `.env`, `.session.json`, or `models/*.onnx`.
