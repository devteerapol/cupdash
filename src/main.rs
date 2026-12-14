// CupDash — เซิร์ฟเวอร์กลางรวมทุกอย่างของระบบ CupCare (Rust Binary เดียวจบ)
// - สร้างตารางฐานข้อมูล PostgreSQL ทั้ง 6 ตาราง + ข้อมูลตั้งต้นให้อัตโนมัติ
// - รับค่าสแกน QR และนับแก้วจากบอร์ด ESP32 (/api/machine/*) + CLI ออกรหัสเครื่อง (`cupdash machine-key`)
// - ระบบสมาชิก: สมัคร/เข้าสู่ระบบด้วยอีเมล + รหัสผ่าน และออก QR Code ให้เครื่องรับแก้ว (/api/member/*)
// - ให้บริการ API + Offline Queue Sync + Real-time SSE กับหน้าเว็บผู้ใช้บน Cloudflare Pages (/api/state, /api/sync, /api/stream)
// - หน้าเว็บ Owner Dashboard (web/) ฝังอยู่ในไฟล์ binary ไฟล์เดียว พร้อม Real-time LISTEN/NOTIFY
mod api;
mod auth;
mod cupcare;
mod live;
mod member;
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
    pub allow_demo_reset: bool,
    pub user_hub: cupcare::UserHub,
}

pub type Shared = Arc<AppState>;

#[tokio::main]
async fn main() {
    if dotenvy::dotenv().is_err() {
        let _ = dotenvy::from_path("/opt/cupdash/.env");
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "cupdash=info,tower_http=warn".into()),
        )
        .init();

    // ใช้ DATABASE_URL ถ้ามี ไม่เช่นนั้นอ่าน PGHOST / PGPORT / PGUSER / PGPASSWORD / PGDATABASE
    let options: PgConnectOptions = match std::env::var("DATABASE_URL") {
        Ok(url) if !url.is_empty() => url.parse().expect("DATABASE_URL ไม่ถูกต้อง"),
        _ => PgConnectOptions::new(),
    };
    let pool = PgPoolOptions::new()
        .max_connections(env_or("PGPOOL_MAX", "10").parse().unwrap_or(10))
        .acquire_timeout(Duration::from_secs(5))
        .connect_lazy_with(options);

    // โหมด CLI สำหรับจัดการรหัสเครื่อง ESP32: `cupdash machine-key ...`
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("machine-key") {
        cupcare::init_database(&pool).await;
        cupcare::cli_machine_key(&pool, &args[2..]).await;
        return;
    }

    let admin_password = std::env::var("ADMIN_PASSWORD").unwrap_or_default();
    if admin_password.chars().count() < 8 {
        eprintln!("[config] ต้องตั้ง ADMIN_PASSWORD ใน .env (อย่างน้อย 8 ตัวอักษร) ก่อนเปิดแดชบอร์ด");
        std::process::exit(1);
    }
    let port: u16 = env_or("PORT", "3000").parse().expect("PORT ต้องเป็นตัวเลข");
    let host = env_or("HOST", "0.0.0.0");
    let tz = env_or("APP_TZ", "Asia/Bangkok");
    let allow_demo_reset = std::env::var("ALLOW_DEMO_RESET").is_ok_and(|v| v == "true");

    // สร้างตารางทั้งหมด + ข้อมูลตั้งต้นให้อัตโนมัติ (รอจนกว่า PostgreSQL พร้อม)
    cupcare::init_database(&pool).await;

    let live = live::Live::new();
    let triggers_ok = live::install_triggers(&pool).await;
    live.set_realtime(triggers_ok);
    if triggers_ok {
        live::spawn_listener(pool.clone(), live.clone());
    } else {
        live::spawn_poller(pool.clone(), live.clone());
    }

    let user_hub = cupcare::UserHub::new();
    // ถ้ามีการแก้ตารางใน Adminer โดยตรง ให้แจ้งหน้าเว็บผู้ใช้โหลดข้อมูลใหม่ด้วย
    {
        let mut rx = live.subscribe();
        let hub = user_hub.clone();
        tokio::spawn(async move {
            while let Ok(msg) = rx.recv().await {
                if msg.contains("\"users\"") || msg.contains("\"rewards\"") || msg.contains("\"RESYNC\"") {
                    hub.notify_changed("*");
                }
            }
        });
    }

    let state: Shared = Arc::new(AppState {
        pool,
        tz,
        sessions: auth::Sessions::default(),
        admin_password,
        live,
        allow_demo_reset,
        user_hub,
    });
    auth::spawn_session_sweeper(state.clone());
    member::spawn_sweeper(state.pool.clone());

    let protected = api::routes()
        .route("/events", get(live::events))
        .route_layer(middleware::from_fn_with_state(state.clone(), auth::require_session));

    let health_route = Router::new()
        .route("/health", get(api::health))
        .layer(cupcare::cors_layer());

    let api = Router::new()
        .merge(health_route)
        .merge(cupcare::user_routes(state.clone()))
        .nest("/member", member::routes(state.clone()))
        .nest("/machine", cupcare::machine_routes(state.clone()))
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
    tracing::info!("CupDash Unified Server พร้อมใช้งานที่ http://{addr}");
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("server error");
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string())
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
