// CupCare Owner Dashboard (Rust)
// - อ่านฐานข้อมูล PostgreSQL ตัวเดียวกับแอปผู้ใช้ (CupCare / server.js) — ไม่ต้องแก้แอปผู้ใช้
// - หน้าเว็บ (web/) ฝังอยู่ในไฟล์ binary ไฟล์เดียว
// - อัปเดต Real-time ผ่าน PostgreSQL LISTEN/NOTIFY -> Server-Sent Events
mod api;
mod auth;
mod live;
mod web;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{Router, middleware, routing::get};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tower_http::compression::CompressionLayer;

pub struct AppState {
    pub pool: PgPool,
    pub tz: String,
    pub sessions: auth::Sessions,
    pub admin_password: String,
    pub live: live::Live,
}

pub type Shared = Arc<AppState>;

#[tokio::main]
async fn main() {
    let _ = dotenvy::dotenv();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "cupdash=info,tower_http=warn".into()),
        )
        .init();

    let admin_password = std::env::var("ADMIN_PASSWORD").unwrap_or_default();
    if admin_password.chars().count() < 8 {
        eprintln!("[config] ต้องตั้ง ADMIN_PASSWORD ใน .env (อย่างน้อย 8 ตัวอักษร) ก่อนเปิดแดชบอร์ด");
        std::process::exit(1);
    }
    let port: u16 = env_or("PORT", "3001").parse().expect("PORT ต้องเป็นตัวเลข");
    let host = env_or("HOST", "0.0.0.0");
    let tz = env_or("APP_TZ", "Asia/Bangkok");

    // ใช้ DATABASE_URL ถ้ามี ไม่เช่นนั้นอ่าน PGHOST / PGPORT / PGUSER / PGPASSWORD / PGDATABASE (เหมือน server.js)
    let options: PgConnectOptions = match std::env::var("DATABASE_URL") {
        Ok(url) if !url.is_empty() => url.parse().expect("DATABASE_URL ไม่ถูกต้อง"),
        _ => PgConnectOptions::new(),
    };
    let pool = PgPoolOptions::new()
        .max_connections(env_or("PGPOOL_MAX", "8").parse().unwrap_or(8))
        .acquire_timeout(Duration::from_secs(5))
        .connect_lazy_with(options);

    wait_for_tables(&pool).await;

    let live = live::Live::new();
    let triggers_ok = live::install_triggers(&pool).await;
    live.set_realtime(triggers_ok);
    if triggers_ok {
        live::spawn_listener(pool.clone(), live.clone());
    } else {
        live::spawn_poller(pool.clone(), live.clone());
    }

    let state: Shared = Arc::new(AppState {
        pool,
        tz,
        sessions: auth::Sessions::default(),
        admin_password,
        live,
    });
    auth::spawn_session_sweeper(state.clone());

    let protected = api::routes()
        .route("/events", get(live::events))
        .route_layer(middleware::from_fn_with_state(state.clone(), auth::require_session));

    let api = Router::new()
        .route("/health", get(api::health))
        .route("/login", axum::routing::post(auth::login))
        .route("/logout", axum::routing::post(auth::logout))
        .merge(protected)
        .fallback(|| async { (axum::http::StatusCode::NOT_FOUND, axum::Json(serde_json::json!({ "error": "not found" }))) });

    let app = Router::new()
        .nest("/api", api)
        .merge(web::routes())
        .layer(CompressionLayer::new())
        .with_state(state);

    let addr: SocketAddr = format!("{host}:{port}").parse().expect("HOST/PORT ไม่ถูกต้อง");
    let listener = tokio::net::TcpListener::bind(addr).await.expect("เปิดพอร์ตไม่ได้");
    tracing::info!("CupCare Dashboard พร้อมใช้งานที่ http://{addr}");
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("server error");
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string())
}

/// ตารางถูกสร้างโดยแอปผู้ใช้ (server.js) — ถ้ายังไม่มี ให้รอจนกว่าจะพร้อม (เหมือน server.js ที่รอ DB)
async fn wait_for_tables(pool: &PgPool) {
    let mut attempt: u64 = 1;
    loop {
        let res: Result<(bool,), _> = sqlx::query_as(
            "SELECT to_regclass('public.users') IS NOT NULL AND to_regclass('public.cup_returns') IS NOT NULL
                AND to_regclass('public.redemptions') IS NOT NULL AND to_regclass('public.rewards') IS NOT NULL",
        )
        .fetch_one(pool)
        .await;
        match res {
            Ok((true,)) => {
                tracing::info!("[db] ready");
                return;
            }
            Ok((false,)) => tracing::warn!("[db] ยังไม่พบตารางของ CupCare — เปิดแอปผู้ใช้ (server.js) ครั้งแรกเพื่อสร้างตาราง"),
            Err(e) => tracing::warn!("[db] เชื่อมต่อไม่ได้ (ครั้งที่ {attempt}): {e}"),
        }
        let wait = (attempt * 2).min(30);
        tokio::time::sleep(Duration::from_secs(wait)).await;
        attempt += 1;
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
    tracing::info!("กำลังปิดระบบ");
    // หน้าแดชบอร์ดที่เปิดค้างถือการเชื่อมต่อ SSE ไว้ -> ไม่รอเกิน 3 วินาที
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        std::process::exit(0);
    });
}
