//! CLI: login | list | counts | sync | worker | serve | doctor | ocr | extract-order-id | status | rekap-harian

use anyhow::Context;
use chrono::NaiveDate;
use clap::{Parser, Subcommand};
use orders::{
    accounts,
    api::{self, ApiState},
    catalog, daily_infographic, daily_report, db, login, screen_ocr, sync, CaptchaOcr, Config,
    OrderListQuery, OrderSummary, OrdersApi, SessionData,
};
use std::net::SocketAddr;
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "orders",
    about = "BigSeller sync worker + internal order API",
    version
)]
struct Cli {
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Login with BS_ACCOUNT / BS_PASSWORD (OCR captcha, save session)
    Login {
        #[arg(long, env = "BS_LOGIN_ATTEMPTS")]
        attempts: Option<usize>,
    },

    /// List orders from BigSeller (requires prior login)
    List {
        #[arg(long, default_value = "new")]
        status: String,
        #[arg(long, default_value_t = 1)]
        page: u32,
        #[arg(long, default_value_t = 50)]
        page_size: u32,
        #[arg(long)]
        json: bool,
    },

    /// Order status counts from BigSeller
    Counts {
        #[arg(long)]
        json: bool,
    },

    /// One-shot: pull BigSeller → Postgres
    Sync {
        /// Status bucket: new | cancel | all | history | <raw status>
        ///
        /// `history` = full historical backfill (completed/shipped/canceled/…).
        #[arg(long, default_value = "new")]
        status: String,
        /// Pull a single marketplace order number (search + upsert).
        #[arg(long)]
        order_no: Option<String>,
    },

    /// Long-running: poll new + evening cancel + outbox + auto re-login
    Worker,

    /// HTTP API (lookup / events / cancel report / sync status)
    Serve {
        #[arg(long, env = "API_BIND")]
        bind: Option<String>,
    },

    /// Check env, DB, session, OCR model
    Doctor,

    /// OCR a local captcha image (debug — BigSeller captcha model)
    Ocr { path: PathBuf },

    /// Extract marketplace order number from a Shopee/WA screenshot (`ocrs`)
    ExtractOrderId {
        path: PathBuf,
        /// Print all OCR lines, not only the best order id
        #[arg(long)]
        raw: bool,
        /// Print all candidate ids (JSON lines)
        #[arg(long)]
        all: bool,
    },

    /// Show session file status
    Status,

    /// Import product catalog (ART + HPP) from normalized marketplace xlsx
    CatalogImport {
        /// Path to xlsx (default: MARKETPLACE_PRICE_2026_NORMALIZED.xlsx)
        #[arg(long)]
        path: Option<PathBuf>,
        /// Print JSON counts
        #[arg(long)]
        json: bool,
    },

    /// Rekap harian order → PNG (SKU sama digabung). Opsional upload temp.sh.
    RekapHarian {
        /// Tanggal YYYY-MM-DD (default: hari ini, zona UTC+offset)
        #[arg(long)]
        date: Option<String>,
        /// Offset jam dari UTC (Asia/Jakarta = 7)
        #[arg(long, default_value_t = 7)]
        tz_offset: i32,
        /// Sertakan order canceled
        #[arg(long)]
        include_canceled: bool,
        /// Path output PNG (default: logs/rekap-harian-YYYY-MM-DD.png)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Juga simpan SVG mentah di samping PNG
        #[arg(long)]
        svg: bool,
        /// Upload PNG ke temp.sh dan cetak URL
        #[arg(long)]
        upload: bool,
        /// Cetak ringkasan JSON ke stdout (tanpa PNG base64)
        #[arg(long)]
        json: bool,
    },

    /// Rekap sore hari ini → PNG infographic. Opsional kirim Wazapin.
    RekapSore {
        /// Path output PNG (default: logs/rekap-sore-YYYY-MM-DD.png)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Cetak model JSON ke stdout
        #[arg(long)]
        json: bool,
        /// Kirim PNG ke group Wazapin setelah generate
        #[arg(long)]
        send: bool,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    if let Ok(manifest) = std::env::var("CARGO_MANIFEST_DIR") {
        let _ = dotenvy::from_path(std::path::Path::new(&manifest).join(".env"));
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                EnvFilter::new("info,ort=error,ort::logging=error,ort_sys=error")
            }),
        )
        .init();

    let cli = Cli::parse();
    let mut cfg = Config::from_env().context("load config")?;

    match cli.cmd {
        Command::Login { attempts } => {
            if let Some(a) = attempts {
                cfg.login_attempts = a;
            }
            cfg.validate_paths()?;
            let ocr = CaptchaOcr::load(&cfg.model_path, &cfg.charset_path, cfg.ocr_threads)?;
            ocr.warmup()?;
            let result = login(&cfg, &ocr).await?;
            println!(
                "OK login in {} attempt(s), captcha={}, session={}",
                result.attempts,
                result.captcha_used,
                cfg.session_path.display()
            );
            if result.session.has_auth() {
                println!(
                    "auth: muc_token present ({} cookies)",
                    result.session.cookies.len()
                );
            } else {
                println!("auth: warning — no muc_token in session; API calls may fail");
            }
            // Persist tenant + session to DB when DATABASE_URL is set.
            if let Ok(db_url) = cfg.require_database_url() {
                match db::connect(db_url).await {
                    Ok(pool) => match sync::bootstrap_account(&pool, &cfg).await {
                        Ok(acct) => {
                            let _ =
                                accounts::save_session_row(&pool, acct.id, &result.session).await;
                            println!(
                                "account: id={} code={} login={}",
                                acct.id, acct.code, acct.login_account
                            );
                        }
                        Err(e) => eprintln!("warn: could not upsert bs_accounts: {e}"),
                    },
                    Err(e) => eprintln!("warn: db connect failed: {e}"),
                }
            }
        }

        Command::List {
            status,
            page,
            page_size,
            json,
        } => {
            let session = SessionData::load(&cfg.session_path)?;
            let api = OrdersApi::new(&cfg.base_url, &session)?;
            let mut q = if matches!(
                status.as_str(),
                "completed" | "shipped" | "canceled" | "cancelled"
            ) {
                OrderListQuery::historical(&status)
            } else {
                OrderListQuery::active(&status)
            };
            q.page_no = page;
            q.page_size = page_size;
            let page = api.page_list(&q).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&page.raw)?);
            } else {
                println!("total={} rows={}", page.total, page.rows.len());
                for (i, row) in page.rows.iter().enumerate() {
                    let s = OrderSummary::from_row(row);
                    println!(
                        "{:>3}. {} | {} | {} | {} | {}",
                        i + 1,
                        s.platform_order_id.as_deref().unwrap_or("-"),
                        s.platform.as_deref().unwrap_or("-"),
                        s.shop_name.as_deref().unwrap_or("-"),
                        s.buyer.as_deref().unwrap_or("-"),
                        s.amount.as_deref().unwrap_or("-"),
                    );
                }
            }
        }

        Command::Counts { json } => {
            let session = SessionData::load(&cfg.session_path)?;
            let api = OrdersApi::new(&cfg.base_url, &session)?;
            let data = api.status_counts().await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&data)?);
            } else if let Some(obj) = data.as_object() {
                let mut keys: Vec<_> = obj.keys().collect();
                keys.sort();
                for k in keys {
                    println!("{k}: {}", obj[k]);
                }
            } else {
                println!("{}", serde_json::to_string_pretty(&data)?);
            }
        }

        Command::Sync { status, order_no } => {
            let db_url = cfg.require_database_url()?;
            let pool = db::connect(db_url).await?;
            db::ping(&pool).await?;
            let account = sync::bootstrap_account(&pool, &cfg).await?;
            let ctx = sync::SyncContext {
                account_id: Some(account.id),
                account_code: Some(account.code.clone()),
            };
            println!("account id={} code={}", account.id, account.code);

            let session = SessionData::load(&cfg.session_path)?;
            let api = OrdersApi::new(&cfg.base_url, &session)?;

            if let Some(no) = order_no {
                let s = sync::sync_one_order_no(&pool, &api, &no, &ctx).await?;
                println!(
                    "search {}: pages={} upserted={} created={} state_changed={}",
                    no, s.pages, s.upserted, s.created, s.state_changed
                );
                return Ok(());
            }

            match status.as_str() {
                "all" => {
                    let s = sync::sync_new_orders(&pool, &api, &ctx).await?;
                    println!(
                        "new: pages={} upserted={} created={}",
                        s.pages, s.upserted, s.created
                    );
                    let stats = sync::sync_cancel_related(&pool, &api, &ctx).await?;
                    for s in stats {
                        println!(
                            "{}: pages={} upserted={} created={}",
                            s.kind, s.pages, s.upserted, s.created
                        );
                    }
                }
                "history" | "historical" | "backfill" => {
                    println!("historical backfill (historyOrder + no packState filter)…");
                    let stats = sync::sync_historical_all(&pool, &api, &ctx).await?;
                    let mut total_up = 0i32;
                    let mut total_new = 0i32;
                    for s in &stats {
                        total_up += s.upserted;
                        total_new += s.created;
                        println!(
                            "{}: pages={} upserted={} created={} state_changed={}",
                            s.kind, s.pages, s.upserted, s.created, s.state_changed
                        );
                    }
                    println!(
                        "history done: buckets={} upserted={} created={}",
                        stats.len(),
                        total_up,
                        total_new
                    );
                }
                "cancel" | "canceled" | "in-cancel" => {
                    let stats = sync::sync_cancel_related(&pool, &api, &ctx).await?;
                    for s in stats {
                        println!(
                            "{}: pages={} upserted={} created={}",
                            s.kind, s.pages, s.upserted, s.created
                        );
                    }
                }
                other => {
                    // bare status name: use historical flags for archive tabs
                    let historical =
                        matches!(other, "completed" | "shipped" | "canceled" | "cancelled");
                    let s = sync::sync_status_bucket_with(
                        &pool,
                        &api,
                        other,
                        &ctx,
                        sync::SyncBucketOpts {
                            page_size: 50,
                            max_pages: if historical { 500 } else { 80 },
                            historical,
                            page_delay_ms: if historical { 1200 } else { 0 },
                        },
                    )
                    .await?;
                    println!(
                        "{}: pages={} upserted={} created={} state_changed={}",
                        s.kind, s.pages, s.upserted, s.created, s.state_changed
                    );
                }
            }
        }

        Command::Worker => {
            let db_url = cfg.require_database_url()?;
            let pool = db::connect(db_url).await?;
            db::ping(&pool).await?;
            let wcfg = sync::WorkerConfig {
                new_interval_secs: cfg.sync_new_interval_secs,
                reconcile_cap: cfg.reconcile_cap,
                cancel_hour_local: cfg.cancel_hour_local,
                cancel_minute_local: cfg.cancel_minute_local,
                work_hour_start_min: cfg.work_hour_start_min,
                work_hour_end_min: cfg.work_hour_end_min,
                wa_webhook_url: cfg.wa_webhook_url.clone(),
                wa_webhook_token: cfg.wa_webhook_token.clone(),
                wazapin: cfg.wazapin.clone(),
                auto_relogin: cfg.auto_relogin,
            };
            println!(
                "worker: new every {}s, cancel {:02}:{:02} local, work {:02}:{:02}–{:02}:{:02} WIB, batch_pagi {}, batch_siang {}, auto_print={}, instant_batch_every {}m, auto_relogin={}, webhook={}, wazapin_instant={}, wazapin_cancel={}, wazapin_batch={}",
                wcfg.new_interval_secs,
                wcfg.cancel_hour_local,
                wcfg.cancel_minute_local,
                wcfg.work_hour_start_min / 60,
                wcfg.work_hour_start_min % 60,
                wcfg.work_hour_end_min / 60,
                wcfg.work_hour_end_min % 60,
                std::env::var("BATCH_PAGI_HOUR")
                    .unwrap_or_else(|_| "07:50".into()),
                std::env::var("BATCH_SIANG_HOUR")
                    .unwrap_or_else(|_| "13:05".into()),
                cfg.auto_print,
                std::env::var("INSTANT_BATCH_INTERVAL_MIN")
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(5),
                wcfg.auto_relogin,
                wcfg.wa_webhook_url.is_some(),
                wcfg.wazapin
                    .as_ref()
                    .map(|w| w.enabled_for_instant())
                    .unwrap_or(false),
                wcfg.wazapin
                    .as_ref()
                    .map(|w| w.enabled_for_cancel())
                    .unwrap_or(false),
                wcfg.wazapin
                    .as_ref()
                    .map(|w| w.enabled_for_batch())
                    .unwrap_or(false)
            );
            sync::run_worker(pool, cfg, wcfg).await?;
        }

        Command::Serve { bind } => {
            let db_url = cfg.require_database_url()?;
            let pool = db::connect(db_url).await?;
            db::ping(&pool).await?;
            let bind_s = bind.unwrap_or(cfg.api_bind.clone());
            let addr: SocketAddr = bind_s
                .parse()
                .with_context(|| format!("invalid API_BIND / --bind: {bind_s}"))?;
            if cfg.api_token.is_none() {
                tracing::warn!("API_TOKEN not set — API is open (dev only)");
            }
            let state = ApiState {
                pool,
                api_token: cfg.api_token.clone(),
                instant_webhook: orders::webhook::InstantWebhook::from_env(&cfg)?,
                web_dist: cfg.web_dist.clone(),
                base_url: cfg.base_url.clone(),
                session_path: cfg.session_path.clone(),
                sync_progress: orders::ondemand::progress_handle(),
            };
            api::serve(state, addr).await?;
        }

        Command::Doctor => {
            run_doctor(&cfg).await?;
        }

        Command::Ocr { path } => {
            cfg.validate_paths()?;
            let ocr = CaptchaOcr::load(&cfg.model_path, &cfg.charset_path, cfg.ocr_threads)?;
            ocr.warmup()?;
            let bytes = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
            let t0 = std::time::Instant::now();
            let text = ocr.classify_bytes(&bytes)?;
            println!("{text}\t{:.0?}", t0.elapsed());
        }

        Command::ExtractOrderId { path, raw, all } => {
            let t0 = std::time::Instant::now();
            let lines = screen_ocr::ocr_image_lines(&path)
                .with_context(|| format!("screen OCR {}", path.display()))?;
            if raw {
                for line in &lines {
                    println!("{line}");
                }
            }
            let hits = screen_ocr::extract_order_ids(&lines);
            if all {
                for h in &hits {
                    println!("{}\t{:?}\tlabeled={}", h.id, h.kind, h.labeled);
                }
            } else if let Some(best) = hits.first() {
                println!("{}", best.id);
            } else if !raw {
                anyhow::bail!("no order id found in {}", path.display());
            }
            eprintln!("ok in {:.0?}", t0.elapsed());
        }

        Command::Status => match SessionData::load(&cfg.session_path) {
            Ok(s) => {
                println!("session: {}", cfg.session_path.display());
                println!("account: {:?}", s.account);
                println!("saved_at: {:?}", s.saved_at);
                println!("cookies: {}", s.cookies.len());
                println!(
                    "muc_token: {}",
                    if s.cookies.contains_key("muc_token") {
                        "yes"
                    } else {
                        "no"
                    }
                );
                println!(
                    "database: {}",
                    if cfg.database_url.is_some() {
                        "set"
                    } else {
                        "missing"
                    }
                );
                println!(
                    "account_code: {}",
                    cfg.account_code.as_deref().unwrap_or("default")
                );
            }
            Err(e) => {
                println!("no session ({}): {}", cfg.session_path.display(), e);
                std::process::exit(1);
            }
        },

        Command::CatalogImport { path, json } => {
            let db_url = cfg.require_database_url()?;
            let pool = db::connect(db_url).await?;
            db::ping(&pool).await?;
            let path = path.unwrap_or_else(|| {
                let cwd = PathBuf::from(catalog::DEFAULT_WORKBOOK);
                if cwd.is_file() {
                    cwd
                } else {
                    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(catalog::DEFAULT_WORKBOOK)
                }
            });
            let result = catalog::import_from_path(&pool, &path)
                .await
                .with_context(|| format!("import {}", path.display()))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                println!(
                    "catalog import {}: inserted={} updated={} skipped={} totalRows={}",
                    path.display(),
                    result.inserted,
                    result.updated,
                    result.skipped,
                    result.total_rows
                );
            }
        }

        Command::RekapHarian {
            date,
            tz_offset,
            include_canceled,
            out,
            svg,
            upload,
            json,
        } => {
            let db_url = cfg.require_database_url()?;
            let pool = db::connect(db_url).await?;
            db::ping(&pool).await?;

            let day = if let Some(s) = date {
                NaiveDate::parse_from_str(&s, "%Y-%m-%d")
                    .with_context(|| format!("parse date {s} (want YYYY-MM-DD)"))?
            } else {
                // "today" in the requested offset (not server Local alone).
                let now_utc = chrono::Utc::now();
                (now_utc + chrono::Duration::hours(tz_offset as i64)).date_naive()
            };

            let rekap =
                daily_report::load_daily_rekap(&pool, day, tz_offset, include_canceled).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rekap)?);
            } else {
                println!(
                    "rekap {} · orders={} qty={} sku_lines={} gmv={}",
                    rekap.date,
                    rekap.order_count,
                    rekap.item_qty,
                    rekap.sku_lines,
                    rekap.gmv.as_deref().unwrap_or("-")
                );
            }

            let svg_str = daily_report::rekap_to_svg(&rekap);
            let png = daily_report::svg_to_png(&svg_str)?;
            let out_path = out.unwrap_or_else(|| daily_report::default_png_path(day));
            daily_report::write_png(&out_path, &png)?;
            println!("png: {} ({} bytes)", out_path.display(), png.len());

            if svg {
                let svg_path = out_path.with_extension("svg");
                std::fs::write(&svg_path, svg_str.as_bytes())?;
                println!("svg: {}", svg_path.display());
            }

            if upload {
                let name = out_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("rekap-harian.png");
                let url = daily_report::upload_temp_sh(&png, name).await?;
                println!("temp.sh: {url}");
            }
        }

        Command::RekapSore { out, json, send } => {
            let db_url = cfg.require_database_url()?;
            let pool = db::connect(db_url).await?;
            db::ping(&pool).await?;

            let report = daily_infographic::load_daily_infographic(&pool, None, None).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "rekap-sore {} · orders={} qty={} gmv={} cancel={}",
                    report.date,
                    report.current.order_count,
                    report.current.qty,
                    report.current.gmv,
                    report.current.cancel_n
                );
            }

            let png = daily_infographic::render_png(&report)?;
            let out_path = out.unwrap_or_else(|| daily_infographic::default_png_path(report.date));
            daily_report::write_png(&out_path, &png)?;
            println!("png: {} ({} bytes)", out_path.display(), png.len());

            if send {
                let wz_cfg = cfg
                    .wazapin
                    .clone()
                    .or_else(orders::wazapin::WazapinConfig::from_env)
                    .ok_or_else(|| anyhow::anyhow!("WAZAPIN_API_KEY / CHANNEL / GROUP not set"))?;
                let client = orders::wazapin::WazapinClient::new(wz_cfg)?;
                let caption = format!(
                    "Rekap hari ini {}\nOmset {} · Order {} · Qty {} · Cancel {}",
                    report.date.format("%d/%m/%Y"),
                    report.current.gmv.round() as i64,
                    report.current.order_count,
                    report.current.qty,
                    report.current.cancel_n
                );
                let filename = out_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("rekap-sore.png");
                println!("sending …");
                let r = client
                    .send_png_bytes(&png, filename, &caption, false)
                    .await?;
                println!("ok msg_id={}", r.id);
            }
        }
    }

    Ok(())
}

async fn run_doctor(cfg: &Config) -> anyhow::Result<()> {
    let mut ok = true;
    println!("== orders doctor ==");

    // Env
    let checks = [
        (
            "BS_ACCOUNT",
            cfg.account.as_ref().map(|s| !s.is_empty()).unwrap_or(false),
        ),
        (
            "BS_PASSWORD",
            cfg.password
                .as_ref()
                .map(|s| !s.is_empty())
                .unwrap_or(false),
        ),
        (
            "DATABASE_URL",
            cfg.database_url
                .as_ref()
                .map(|s| !s.is_empty())
                .unwrap_or(false),
        ),
        (
            "API_TOKEN",
            cfg.api_token
                .as_ref()
                .map(|s| !s.is_empty())
                .unwrap_or(false),
        ),
    ];
    for (name, good) in checks {
        println!("  env {name}: {}", if good { "ok" } else { "MISSING" });
        if !good && name != "API_TOKEN" {
            // API_TOKEN warning only
            if name != "API_TOKEN" {
                ok = false;
            }
        }
        if !good && name == "API_TOKEN" {
            println!("         (warn: API open without token)");
        }
        if !good && (name == "BS_ACCOUNT" || name == "BS_PASSWORD" || name == "DATABASE_URL") {
            ok = false;
        }
    }
    println!(
        "  BS_ACCOUNT_CODE: {}",
        cfg.account_code.as_deref().unwrap_or("default")
    );
    println!("  AUTO_RELOGIN: {}", cfg.auto_relogin);
    println!("  SYNC_NEW_INTERVAL_SECS: {}", cfg.sync_new_interval_secs);
    println!(
        "  CANCEL local: {:02}:{:02}",
        cfg.cancel_hour_local, cfg.cancel_minute_local
    );

    // Paths
    match cfg.validate_paths() {
        Ok(()) => println!("  OCR model: ok ({})", cfg.model_path.display()),
        Err(e) => {
            println!("  OCR model: FAIL ({e})");
            ok = false;
        }
    }
    println!(
        "  charset: {}",
        if cfg.charset_path.is_file() {
            "ok"
        } else {
            "MISSING"
        }
    );

    // Session
    match SessionData::load(&cfg.session_path) {
        Ok(s) => {
            println!(
                "  session file: ok (muc_token={}, cookies={})",
                s.has_auth(),
                s.cookies.len()
            );
            if s.has_auth() {
                match OrdersApi::new(&cfg.base_url, &s) {
                    Ok(api) => match api.is_login().await {
                        Ok(true) => println!("  BigSeller isLogin: true"),
                        Ok(false) => {
                            println!("  BigSeller isLogin: false (need login)");
                            ok = false;
                        }
                        Err(e) => {
                            println!("  BigSeller isLogin: error ({e})");
                            ok = false;
                        }
                    },
                    Err(e) => println!("  BigSeller client: error ({e})"),
                }
            }
        }
        Err(_) => println!("  session file: missing (run `orders login`)"),
    }

    // DB
    if let Some(url) = cfg.database_url.as_deref() {
        match db::connect(url).await {
            Ok(pool) => match db::ping(&pool).await {
                Ok(()) => {
                    println!("  postgres: ok");
                    let n = accounts::count_orders(&pool, None).await.unwrap_or(-1);
                    println!("  orders cached: {n}");
                    if let Ok(summary) = accounts::latest_sync_summary(&pool).await {
                        if let Some(arr) = summary.get("recentRuns").and_then(|v| v.as_array()) {
                            println!("  recent sync_runs: {}", arr.len());
                            if let Some(last) = arr.first() {
                                println!(
                                    "    last: kind={} status={} rows={}",
                                    last.get("kind").and_then(|v| v.as_str()).unwrap_or("?"),
                                    last.get("status").and_then(|v| v.as_str()).unwrap_or("?"),
                                    last.get("rowsUpserted")
                                        .and_then(|v| v.as_i64())
                                        .unwrap_or(0)
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    println!("  postgres ping: FAIL ({e})");
                    ok = false;
                }
            },
            Err(e) => {
                println!("  postgres connect: FAIL ({e})");
                ok = false;
            }
        }
    }

    if ok {
        println!("== doctor: OK ==");
        Ok(())
    } else {
        println!("== doctor: ISSUES (see above) ==");
        std::process::exit(1);
    }
}
