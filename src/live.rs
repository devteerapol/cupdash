// Real-time: PostgreSQL LISTEN/NOTIFY -> broadcast -> Server-Sent Events (SSE)
// - ติดตั้ง trigger บนตารางของ CupCare ให้ส่ง pg_notify ทุกครั้งที่ข้อมูลเปลี่ยน
//   (ไม่ว่าข้อมูลจะมาจากแอปมือถือ, ESP32 หรือแก้ใน Adminer ก็เห็นทันที)
// - ถ้าติดตั้ง trigger ไม่ได้ (สิทธิ์ไม่พอ) จะสลับไปตรวจการเปลี่ยนแปลงทุก 5 วินาทีแทน
use std::{
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    extract::State,
    http::{HeaderValue, header},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use futures_util::{Stream, StreamExt, stream};
use sqlx::{PgPool, postgres::PgListener};
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;

use crate::Shared;

const CHANNEL: &str = "cupcare_changes";
const TABLES: [&str; 4] = ["cup_returns", "redemptions", "users", "rewards"];

#[derive(Clone)]
pub struct Live {
    tx: broadcast::Sender<String>,
    realtime: Arc<AtomicBool>,
}

impl Live {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(128);
        Self { tx, realtime: Arc::new(AtomicBool::new(false)) }
    }

    pub fn set_realtime(&self, on: bool) {
        self.realtime.store(on, Ordering::Relaxed);
    }

    fn realtime(&self) -> bool {
        self.realtime.load(Ordering::Relaxed)
    }

    fn publish(&self, payload: String) {
        // ไม่มีหน้าเว็บเปิดอยู่ = ไม่มีผู้รับ -> ไม่เป็นไร
        let _ = self.tx.send(payload);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.tx.subscribe()
    }
}

/// สร้าง trigger ส่ง NOTIFY (ทำซ้ำได้ปลอดภัย) — คืน false ถ้าสิทธิ์ไม่พอ
pub async fn install_triggers(pool: &PgPool) -> bool {
    let result: Result<(), sqlx::Error> = async {
        let mut tx = pool.begin().await?;
        // กันหลาย process ติดตั้งพร้อมกัน
        sqlx::query("SELECT pg_advisory_xact_lock(424243)").execute(&mut *tx).await?;
        sqlx::query(
            r#"CREATE OR REPLACE FUNCTION cupdash_notify() RETURNS trigger LANGUAGE plpgsql AS $$
               BEGIN
                 PERFORM pg_notify('cupcare_changes', json_build_object('table', TG_TABLE_NAME, 'op', TG_OP)::text);
                 RETURN NULL;
               END $$"#,
        )
        .execute(&mut *tx)
        .await?;
        for table in TABLES {
            // ระดับ statement: sync หลายรายการในครั้งเดียวก็แจ้งแค่ครั้งเดียว
            sqlx::query(&format!("DROP TRIGGER IF EXISTS cupdash_notify ON {table}")).execute(&mut *tx).await?;
            sqlx::query(&format!(
                "CREATE TRIGGER cupdash_notify AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON {table} \
                 FOR EACH STATEMENT EXECUTE FUNCTION cupdash_notify()"
            ))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
    .await;

    match result {
        Ok(()) => {
            tracing::info!("[live] ติดตั้ง trigger แล้ว — อัปเดตแบบ real-time (LISTEN/NOTIFY)");
            true
        }
        Err(e) => {
            tracing::warn!("[live] ติดตั้ง trigger ไม่ได้ ({e}) — ใช้การตรวจทุก 5 วินาทีแทน");
            false
        }
    }
}

/// ฟัง NOTIFY จาก PostgreSQL แล้วกระจายให้ทุกหน้าเว็บที่เปิดอยู่
pub fn spawn_listener(pool: PgPool, live: Live) {
    tokio::spawn(async move {
        let mut backoff = 1u64;
        loop {
            let mut listener = match PgListener::connect_with(&pool).await {
                Ok(l) => l,
                Err(e) => {
                    tracing::warn!("[live] ต่อ LISTEN ไม่ได้: {e}");
                    tokio::time::sleep(Duration::from_secs(backoff)).await;
                    backoff = (backoff * 2).min(30);
                    continue;
                }
            };
            if let Err(e) = listener.listen(CHANNEL).await {
                tracing::warn!("[live] LISTEN ล้มเหลว: {e}");
                tokio::time::sleep(Duration::from_secs(backoff)).await;
                backoff = (backoff * 2).min(30);
                continue;
            }
            backoff = 1;
            // ต่อใหม่ได้ -> แจ้งให้หน้าเว็บโหลดใหม่ เผื่อพลาดการเปลี่ยนแปลงช่วงที่หลุด
            live.publish(r#"{"table":"*","op":"RESYNC"}"#.into());
            loop {
                match listener.recv().await {
                    Ok(n) => live.publish(n.payload().to_string()),
                    Err(e) => {
                        tracing::warn!("[live] การเชื่อมต่อ LISTEN หลุด: {e}");
                        break;
                    }
                }
            }
        }
    });
}

/// สำรองกรณีไม่มี trigger: ตรวจ "ลายนิ้วมือ" ของข้อมูลทุก 5 วินาที
pub fn spawn_poller(pool: PgPool, live: Live) {
    tokio::spawn(async move {
        let mut last: Option<String> = None;
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        loop {
            tick.tick().await;
            let fp: Result<(String,), _> = sqlx::query_as(
                "SELECT concat_ws(':',
                   (SELECT count(*) FROM cup_returns), (SELECT max(synced_at) FROM cup_returns),
                   (SELECT count(*) FROM redemptions), (SELECT max(synced_at) FROM redemptions),
                   (SELECT count(*) FROM users), (SELECT count(*) FROM rewards))",
            )
            .fetch_one(&pool)
            .await;
            if let Ok((fp,)) = fp {
                if last.as_ref().is_some_and(|l| *l != fp) {
                    live.publish(r#"{"table":"*","op":"POLL"}"#.into());
                }
                last = Some(fp);
            }
        }
    });
}

/// GET /api/events — Server-Sent Events
pub async fn events(State(state): State<Shared>) -> Response {
    let live = state.live.clone();
    let hello = Event::default()
        .event("hello")
        .data(format!(r#"{{"realtime":{}}}"#, live.realtime()));
    let first = stream::once(async move { Ok::<_, Infallible>(hello) });
    let changes = BroadcastStream::new(live.tx.subscribe()).map(|msg| {
        // ตามไม่ทัน (lagged) ก็ถือว่า "มีการเปลี่ยนแปลง" ให้หน้าเว็บโหลดใหม่
        let data = msg.unwrap_or_else(|_| r#"{"table":"*","op":"LAGGED"}"#.into());
        Ok::<_, Infallible>(Event::default().event("change").data(data))
    });
    let stream: std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>> = Box::pin(first.chain(changes));

    // keep-alive ทุก 15 วินาที กัน Cloudflare ตัดการเชื่อมต่อที่เงียบนานเกิน 100 วินาที
    let mut res = Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))).into_response();
    let headers = res.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache, no-transform"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    res
}
