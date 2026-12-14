// ระบบหลังบ้านหลักของ CupCare ที่รวมอยู่ใน cupdash ตัวเดียว:
// 1. สร้างตารางทั้ง 6 ตาราง + ข้อมูลตั้งต้นให้อัตโนมัติเมื่อเปิดเซิร์ฟเวอร์ครั้งแรก
// 2. รับคำสั่งสแกน QR และนับแก้วจากบอร์ด ESP32 (/api/machine/heartbeat, /scan, /complete, /cancel)
// 3. ให้บริการข้อมูลและ Offline Queue Sync กับเว็บผู้ใช้บน Cloudflare Pages (/api/state, /api/sync, /api/reset, /api/stream)
// 4. คำสั่ง CLI ออกรหัสประจำเครื่อง ESP32: `cupdash machine-key CC-M01 "ชื่อเครื่อง"`
use std::{
    convert::Infallible,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Extension, Json, Router,
    extract::{Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{Stream, StreamExt, stream};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{FromRow, PgPool};
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;
use tower_http::cors::{AllowOrigin, CorsLayer};

use crate::{
    Shared,
    member::{self, Member},
};

pub(crate) const POINTS_PER_CUP: i32 = 1;
/// เกณฑ์ระดับสมาชิกจากคะแนนที่ได้รับทั้งหมด (ตรงกับ src/utils/memberTier.js ของแอปผู้ใช้)
const TIER_SILVER: i32 = 20;
const TIER_GOLD: i32 = 50;
const MAX_CUPS_PER_SESSION: i32 = 50;
const MAX_ITEMS_PER_SYNC: usize = 500;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS users (
  id           TEXT PRIMARY KEY,
  name         TEXT NOT NULL,
  short_name   TEXT NOT NULL,
  phone        TEXT,
  email        TEXT,
  member_since DATE NOT NULL DEFAULT CURRENT_DATE,
  created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS rewards (
  id              TEXT PRIMARY KEY,
  name            TEXT NOT NULL,
  description     TEXT NOT NULL DEFAULT '',
  points_required INTEGER NOT NULL CHECK (points_required > 0),
  category        TEXT NOT NULL,
  illustration    TEXT NOT NULL,
  sort_order      INTEGER NOT NULL DEFAULT 0,
  active          BOOLEAN NOT NULL DEFAULT true
);

CREATE TABLE IF NOT EXISTS cup_returns (
  id            TEXT PRIMARY KEY,
  session_id    TEXT NOT NULL UNIQUE,
  user_id       TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  machine_id    TEXT NOT NULL,
  quantity      INTEGER NOT NULL CHECK (quantity > 0),
  points_earned INTEGER NOT NULL CHECK (points_earned >= 0),
  status        TEXT NOT NULL DEFAULT 'success',
  occurred_at   TIMESTAMPTZ NOT NULL,
  synced_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS cup_returns_user_idx ON cup_returns (user_id, occurred_at DESC);

CREATE TABLE IF NOT EXISTS redemptions (
  id          TEXT PRIMARY KEY,
  user_id     TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  reward_id   TEXT NOT NULL,
  reward_name TEXT NOT NULL,
  points_used INTEGER NOT NULL CHECK (points_used > 0),
  occurred_at TIMESTAMPTZ NOT NULL,
  synced_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS redemptions_user_idx ON redemptions (user_id, occurred_at DESC);

CREATE TABLE IF NOT EXISTS machines (
  id           TEXT PRIMARY KEY,
  name         TEXT NOT NULL,
  key_hash     TEXT,
  active       BOOLEAN NOT NULL DEFAULT true,
  last_seen_at TIMESTAMPTZ,
  created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS machine_sessions (
  id           TEXT PRIMARY KEY,
  user_id      TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  token        TEXT NOT NULL,
  machine_id   TEXT NOT NULL REFERENCES machines(id),
  status       TEXT NOT NULL DEFAULT 'verified',
  quantity     INTEGER,
  verified_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
  finished_at  TIMESTAMPTZ,
  UNIQUE (user_id, token)
);
"#;

const SEED_CUPS: &[(&str, &str, &str, i32, &str)] = &[
    ("CUP-008", "2026-10-20", "10:30", 3, "CC-M01"),
    ("CUP-007", "2026-10-18", "15:20", 4, "CC-M01"),
    ("CUP-006", "2026-10-16", "08:45", 5, "CC-M02"),
    ("CUP-005", "2026-10-14", "16:17", 4, "CC-M01"),
    ("CUP-004", "2026-10-12", "11:30", 6, "CC-M01"),
    ("CUP-003", "2026-10-09", "13:05", 3, "CC-M02"),
    ("CUP-002", "2026-10-06", "09:40", 5, "CC-M01"),
    ("CUP-001", "2026-10-02", "17:10", 5, "CC-M01"),
];

const SEED_REWARDS: &[(&str, &str, &str, i32, &str, &str)] = &[
    (
        "RWD-001",
        "เครื่องดื่มฟรี 1 แก้ว",
        "เมนูที่ร่วมรายการ ขนาดปกติ (สิทธิประโยชน์ตัวอย่าง)",
        10,
        "drink",
        "drink",
    ),
    (
        "RWD-002",
        "ส่วนลด 10%",
        "ใช้กับร้านค้าที่ร่วมรายการ (คูปองส่วนลดตัวอย่าง)",
        15,
        "discount",
        "percent",
    ),
    (
        "RWD-004",
        "คูปองส่วนลด 50 บาท",
        "เมื่อซื้อครบ 150 บาท (สิทธิประโยชน์ตัวอย่าง)",
        20,
        "discount",
        "coupon",
    ),
    (
        "RWD-003",
        "แก้วน้ำ Limited Edition",
        "แก้วน้ำใช้ซ้ำลาย CupCare (ของรางวัลตัวอย่าง)",
        30,
        "merch",
        "tumbler",
    ),
];

// ---------- Real-time Hub สำหรับแจ้งเตือนมือถือผู้ใช้ผ่าน SSE ----------

#[derive(Clone)]
pub struct UserEvent {
    pub user_id: String,
    pub event: &'static str,
    pub data: String,
}

#[derive(Clone)]
pub struct UserHub {
    tx: broadcast::Sender<UserEvent>,
}

impl UserHub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(256);
        Self { tx }
    }

    pub fn notify_changed(&self, user_id: &str) {
        let _ = self.tx.send(UserEvent {
            user_id: user_id.to_string(),
            event: "data:changed",
            data: json!({ "userId": user_id, "at": now_ms() }).to_string(),
        });
    }

    pub fn notify_session(&self, user_id: &str, payload: Value) {
        let _ = self.tx.send(UserEvent {
            user_id: user_id.to_string(),
            event: "machine:session",
            data: payload.to_string(),
        });
    }
}

// ---------- Helpers ----------

fn valid_id(s: &str, max_len: usize) -> bool {
    let n = s.len();
    (3..=max_len).contains(&n) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn parse_qr(qr: &str) -> Option<(&str, &str)> {
    let rest = qr.trim().strip_prefix("CUPCARE:v1:")?;
    let (user_id, token) = rest.split_once(':')?;
    if !valid_id(user_id, 64) {
        return None;
    }
    let tn = token.len();
    if !(6..=16).contains(&tn) || !token.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()) {
        return None;
    }
    Some((user_id, token))
}

fn valid_machine_session_id(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("QR-") else {
        return false;
    };
    let Some((user_id, token)) = rest.rsplit_once('-') else {
        return false;
    };
    valid_id(user_id, 64)
        && (6..=16).contains(&token.len())
        && token.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

pub(crate) fn sha256_hex(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

fn constant_eq_hex(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn now_epoch() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn parse_rfc3339_epoch(s: &str) -> Option<f64> {
    let s = s.trim();
    if !s.is_ascii() || s.len() < 20 {
        return None;
    }
    let b = s.as_bytes();
    if b[4] != b'-'
        || b[7] != b'-'
        || (b[10] != b'T' && b[10] != b't' && b[10] != b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: i64 = s[5..7].parse().ok()?;
    let day: i64 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let min: i64 = s[14..16].parse().ok()?;
    let sec: i64 = s[17..19].parse().ok()?;
    if !(1970..=2200).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=59).contains(&sec)
    {
        return None;
    }
    let mut rest = &s[19..];
    let mut frac = 0.0f64;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(|c| c.is_ascii_digit()).count();
        if digits_len == 0 {
            return None;
        }
        let digits = &after_dot[..digits_len];
        let take = digits.len().min(6);
        let val: u32 = digits[..take].parse().ok()?;
        frac = f64::from(val) / 10f64.powi(take as i32);
        rest = &after_dot[digits_len..];
    }
    let offset_secs: i64 = if rest == "Z" || rest == "z" {
        0
    } else if (rest.starts_with('+') || rest.starts_with('-')) && rest.len() == 6 && rest.as_bytes()[3] == b':' {
        let sign = if rest.starts_with('+') { 1 } else { -1 };
        let oh: i64 = rest[1..3].parse().ok()?;
        let om: i64 = rest[4..6].parse().ok()?;
        if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
            return None;
        }
        sign * (oh * 3600 + om * 60)
    } else {
        return None;
    };
    let days = days_from_civil(year, month, day);
    let total_secs = days * 86400 + hour * 3600 + min * 60 + sec - offset_secs;
    Some(total_secs as f64 + frac)
}

fn parse_occurred_epoch(value: Option<&str>) -> f64 {
    let now = now_epoch();
    match value.and_then(parse_rfc3339_epoch) {
        Some(ts) if ts.is_finite() && ts <= now + 300.0 => ts,
        _ => now,
    }
}

fn random_cup_id() -> String {
    let ms = now_ms();
    let mut rnd = [0u8; 4];
    rand::rng().fill_bytes(&mut rnd);
    format!("CUP-{ms:X}-{}", hex::encode_upper(rnd))
}

pub(crate) fn db_err_response(e: sqlx::Error) -> Response {
    tracing::error!("[cupcare] db error: {e}");
    (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": "database unavailable" }))).into_response()
}

// ---------- Database Initialization & Seeding ----------

async fn seed_history(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, user_id: &str) -> Result<(), sqlx::Error> {
    for &(id, date, time, qty, machine_id) in SEED_CUPS {
        let ts = format!("{date} {time}:00+07");
        sqlx::query(
            r#"INSERT INTO cup_returns (id, session_id, user_id, machine_id, quantity, points_earned, status, occurred_at)
               VALUES ($1, $2, $3, $4, $5, $6, 'success', $7::timestamptz) ON CONFLICT DO NOTHING"#,
        )
        .bind(id)
        .bind(format!("SEED-{id}"))
        .bind(user_id)
        .bind(machine_id)
        .bind(qty)
        .bind(qty * POINTS_PER_CUP)
        .bind(ts)
        .execute(&mut **tx)
        .await?;
    }
    sqlx::query(
        r#"INSERT INTO redemptions (id, user_id, reward_id, reward_name, points_used, occurred_at)
           VALUES ('RDM-001', $1, 'RWD-001', 'เครื่องดื่มฟรี 1 แก้ว', 10, '2026-10-15 10:20:00+07'::timestamptz)
           ON CONFLICT DO NOTHING"#,
    )
    .bind(user_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn init_database(pool: &PgPool) {
    let mut attempt: u64 = 1;
    loop {
        let res: Result<(), sqlx::Error> = async {
            let mut tx = pool.begin().await?;
            sqlx::query("SELECT pg_advisory_xact_lock(424242)").execute(&mut *tx).await?;
            sqlx::raw_sql(SCHEMA_SQL).execute(&mut *tx).await?;
            sqlx::raw_sql(member::SCHEMA_SQL).execute(&mut *tx).await?;

            // บัญชีตัวอย่าง CC-0001 พร้อมประวัติปลอม สร้างเฉพาะโหมดสาธิต (ALLOW_DEMO_RESET=true)
            // ระบบใช้งานจริงเริ่มจากไม่มีสมาชิก — ไม่สร้างบัญชีตัวอย่างกลับมาเมื่อล้างข้อมูลแล้วรีสตาร์ต
            let demo = std::env::var("ALLOW_DEMO_RESET").is_ok_and(|v| v == "true");
            let has_users: Option<(i32,)> = sqlx::query_as("SELECT 1 FROM users LIMIT 1").fetch_optional(&mut *tx).await?;
            if demo && has_users.is_none() {
                sqlx::query(
                    r#"INSERT INTO users (id, name, short_name, phone, email, member_since)
                       VALUES ('CC-0001', 'คุณผู้ใช้ตัวอย่าง', 'คุณผู้ใช้', '08X-XXX-0001', 'demo@cupcare.example', '2026-10-01'::date)"#,
                )
                .execute(&mut *tx)
                .await?;
                seed_history(&mut tx, "CC-0001").await?;
                tracing::info!("[db] seeded demo user CC-0001");
            }

            let has_machines: Option<(i32,)> =
                sqlx::query_as("SELECT 1 FROM machines LIMIT 1").fetch_optional(&mut *tx).await?;
            if has_machines.is_none() {
                for (id, name) in [("CC-M01", "เครื่องต้นแบบ 01"), ("CC-M02", "เครื่องต้นแบบ 02")] {
                    sqlx::query("INSERT INTO machines (id, name) VALUES ($1, $2) ON CONFLICT DO NOTHING")
                        .bind(id)
                        .bind(name)
                        .execute(&mut *tx)
                        .await?;
                }
                tracing::info!("[db] seeded machines");
            }

            let has_rewards: Option<(i32,)> =
                sqlx::query_as("SELECT 1 FROM rewards LIMIT 1").fetch_optional(&mut *tx).await?;
            if has_rewards.is_none() {
                for (idx, &(id, name, desc, pts, cat, illus)) in SEED_REWARDS.iter().enumerate() {
                    sqlx::query(
                        r#"INSERT INTO rewards (id, name, description, points_required, category, illustration, sort_order)
                           VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING"#,
                    )
                    .bind(id)
                    .bind(name)
                    .bind(desc)
                    .bind(pts)
                    .bind(cat)
                    .bind(illus)
                    .bind(idx as i32)
                    .execute(&mut *tx)
                    .await?;
                }
                tracing::info!("[db] seeded rewards");
            }

            tx.commit().await?;
            Ok(())
        }
        .await;

        match res {
            Ok(()) => {
                tracing::info!("[db] schema & seed ready");
                return;
            }
            Err(e) => {
                let wait = (attempt * 2).min(30);
                tracing::warn!("[db] init failed (ครั้งที่ {attempt}): {e} -> ลองใหม่ใน {wait} วินาที");
                tokio::time::sleep(Duration::from_secs(wait)).await;
                attempt += 1;
            }
        }
    }
}

// ---------- CLI: `cupdash machine-key ...` ----------

#[derive(FromRow)]
struct CliMachineRow {
    id: String,
    name: String,
    active: bool,
    has_key: bool,
    last_seen: Option<String>,
}

pub async fn cli_machine_key(pool: &PgPool, args: &[String]) {
    let arg1 = args.first().map(String::as_str).unwrap_or("");
    let arg2 = args.get(1).map(String::as_str);

    if arg1 == "--list" {
        match sqlx::query_as::<_, CliMachineRow>(
            r#"SELECT id, name, active, key_hash IS NOT NULL AS has_key,
                      to_char(last_seen_at AT TIME ZONE 'Asia/Bangkok', 'YYYY-MM-DD HH24:MI:SS') AS last_seen
                 FROM machines ORDER BY id"#,
        )
        .fetch_all(pool)
        .await
        {
            Ok(rows) => {
                println!("{:<12} | {:<24} | {:<6} | {:<7} | {}", "ID", "NAME", "ACTIVE", "HAS_KEY", "LAST_SEEN");
                println!("{}", "-".repeat(78));
                for r in rows {
                    println!(
                        "{:<12} | {:<24} | {:<6} | {:<7} | {}",
                        r.id,
                        r.name,
                        r.active,
                        r.has_key,
                        r.last_seen.unwrap_or_else(|| "-".into())
                    );
                }
            }
            Err(e) => {
                eprintln!("ผิดพลาด: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    if arg1 == "--disable" {
        let Some(target) = arg2 else {
            eprintln!("วิธีใช้: cupdash machine-key --disable <machineId>");
            std::process::exit(1);
        };
        match sqlx::query("UPDATE machines SET active = false WHERE id = $1")
            .bind(target)
            .execute(pool)
            .await
        {
            Ok(res) => {
                if res.rows_affected() > 0 {
                    println!("ปิดเครื่อง {target} แล้ว");
                } else {
                    println!("ไม่พบเครื่อง {target}");
                }
            }
            Err(e) => {
                eprintln!("ผิดพลาด: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    if arg1.is_empty() || !valid_id(arg1, 32) {
        println!("วิธีใช้:");
        println!("  cupdash machine-key <machineId> [\"ชื่อเครื่อง\"]   (เช่น CC-M01 \"เครื่องหน้าโรงอาหาร\")");
        println!("  cupdash machine-key --list");
        println!("  cupdash machine-key --disable <machineId>");
        std::process::exit(1);
    }

    let mut bytes = [0u8; 24];
    rand::rng().fill_bytes(&mut bytes);
    let key = URL_SAFE_NO_PAD.encode(bytes);
    let hash = sha256_hex(&key);
    let has_name = arg2.is_some();
    let display_name = arg2.unwrap_or(arg1);

    match sqlx::query_as::<_, (String, String)>(
        r#"INSERT INTO machines (id, name, key_hash, active) VALUES ($1, $2, $3, true)
           ON CONFLICT (id) DO UPDATE SET key_hash = EXCLUDED.key_hash, active = true,
             name = CASE WHEN $4 THEN EXCLUDED.name ELSE machines.name END
           RETURNING id, name"#,
    )
    .bind(arg1)
    .bind(display_name)
    .bind(&hash)
    .bind(has_name)
    .fetch_one(pool)
    .await
    {
        Ok((id, name)) => {
            println!();
            println!("เครื่อง:       {id} ({name})");
            println!("MACHINE_ID  = \"{id}\"");
            println!("MACHINE_KEY = \"{key}\"");
            println!();
            println!("คัดลอกค่าด้านบนไปใส่ใน esp32/cupcare_machine/config.h — รหัสนี้จะไม่แสดงอีก");
        }
        Err(e) => {
            eprintln!("ผิดพลาด: {e}");
            std::process::exit(1);
        }
    }
}

// ---------- User State Query ----------

#[derive(Serialize, FromRow)]
struct UserStateUser {
    id: String,
    name: String,
    #[serde(rename = "shortName")]
    short_name: String,
    phone: Option<String>,
    email: Option<String>,
    #[serde(rename = "memberSince")]
    member_since: String,
}

#[derive(Serialize, FromRow)]
struct UserStateReward {
    id: String,
    name: String,
    description: String,
    #[serde(rename = "pointsRequired")]
    points_required: i32,
    category: String,
    illustration: String,
}

#[derive(Serialize, FromRow)]
struct UserStateCup {
    id: String,
    #[serde(rename = "sessionId")]
    session_id: String,
    #[serde(rename = "machineId")]
    machine_id: String,
    #[serde(rename = "machineName")]
    machine_name: Option<String>,
    quantity: i32,
    #[serde(rename = "pointsEarned")]
    points_earned: i32,
    status: String,
    date: String,
    time: String,
}

#[derive(Serialize, FromRow)]
struct UserStateRedemption {
    id: String,
    #[serde(rename = "rewardId")]
    reward_id: String,
    #[serde(rename = "rewardName")]
    reward_name: String,
    #[serde(rename = "pointsUsed")]
    points_used: i32,
    date: String,
    time: String,
}

#[derive(Serialize)]
struct UserState {
    user: UserStateUser,
    rewards: Vec<UserStateReward>,
    #[serde(rename = "cupHistory")]
    cup_history: Vec<UserStateCup>,
    redemptions: Vec<UserStateRedemption>,
    policy: Value,
    /// รหัสลับให้มือถือสร้าง QR เองได้แม้ไม่มีเน็ต (ส่งเฉพาะให้เจ้าของบัญชีที่เข้าสู่ระบบแล้ว)
    #[serde(rename = "qrKey")]
    qr_key: Option<String>,
    /// เวลาของเซิร์ฟเวอร์ (ms) ให้มือถือปรับนาฬิกาตอนสร้าง QR
    #[serde(rename = "serverTime")]
    server_time: u64,
}

async fn fetch_user_state(pool: &PgPool, user_id: &str, tz: &str) -> Result<Option<UserState>, sqlx::Error> {
    let user = sqlx::query_as::<_, UserStateUser>(
        r#"SELECT id, name, short_name, phone, email, to_char(member_since, 'YYYY-MM-DD') AS member_since
             FROM users WHERE id = $1"#,
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;

    let Some(user) = user else {
        return Ok(None);
    };

    let rewards = sqlx::query_as::<_, UserStateReward>(
        r#"SELECT id, name, description, points_required, category, illustration
             FROM rewards WHERE active ORDER BY sort_order, id"#,
    )
    .fetch_all(pool);

    let cups = sqlx::query_as::<_, UserStateCup>(
        r#"SELECT c.id, c.session_id, c.machine_id, m.name AS machine_name, c.quantity,
                  c.points_earned, c.status,
                  to_char(c.occurred_at AT TIME ZONE $2, 'YYYY-MM-DD') AS date,
                  to_char(c.occurred_at AT TIME ZONE $2, 'HH24:MI') AS time
             FROM cup_returns c LEFT JOIN machines m ON m.id = c.machine_id
            WHERE c.user_id = $1 ORDER BY c.occurred_at DESC, c.id DESC"#,
    )
    .bind(user_id)
    .bind(tz)
    .fetch_all(pool);

    let redemptions = sqlx::query_as::<_, UserStateRedemption>(
        r#"SELECT id, reward_id, reward_name, points_used,
                  to_char(occurred_at AT TIME ZONE $2, 'YYYY-MM-DD') AS date,
                  to_char(occurred_at AT TIME ZONE $2, 'HH24:MI') AS time
             FROM redemptions WHERE user_id = $1 ORDER BY occurred_at DESC, id DESC"#,
    )
    .bind(user_id)
    .bind(tz)
    .fetch_all(pool);

    let (rewards, cup_history, redemptions, qr_key) =
        tokio::try_join!(rewards, cups, redemptions, member::qr_secret(pool, user_id))?;
    let policy = json!({ "pointsPerCup": POINTS_PER_CUP, "silver": TIER_SILVER, "gold": TIER_GOLD });
    Ok(Some(UserState { user, rewards, cup_history, redemptions, policy, qr_key, server_time: now_ms() }))
}

// ---------- User Mobile Endpoints (/api/state, /api/sync, /api/reset, /api/stream) ----------
// ทุก endpoint ต้องเข้าสู่ระบบสมาชิกก่อน (member::require_member) และใช้รหัสสมาชิกจาก session เท่านั้น
// ไม่เชื่อ userId ที่เบราว์เซอร์ส่งมา (กันการดูหรือใช้คะแนนของคนอื่น)

async fn get_state(State(state): State<Shared>, Extension(member): Extension<Member>) -> Response {
    match fetch_user_state(&state.pool, &member.user_id, &state.tz).await {
        Ok(Some(s)) => {
            let mut res = Json(s).into_response();
            res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res
        }
        // บัญชีถูกลบไปแล้วแต่ session ยังค้าง -> ให้เข้าสู่ระบบใหม่
        Ok(None) => (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" }))).into_response(),
        Err(e) => db_err_response(e),
    }
}

/// แก้วที่คืนต้องมาจากเครื่องรับแก้วเท่านั้น (/api/machine/complete) — เบราว์เซอร์ส่งมาจะถูกปฏิเสธ
#[derive(Deserialize, Default)]
#[serde(default)]
struct SyncCupInput {
    id: Option<String>,
}

#[derive(Deserialize, Default, Clone)]
#[serde(default, rename_all = "camelCase")]
struct SyncRedemptionInput {
    id: Option<String>,
    reward_id: Option<String>,
    occurred_at: Option<String>,
}

/// userId ที่เบราว์เซอร์ส่งมาไม่ถูกใช้ (ใช้รหัสสมาชิกจาก session แทน)
#[derive(Deserialize, Default)]
#[serde(default)]
struct SyncBody {
    cups: Vec<SyncCupInput>,
    redemptions: Vec<SyncRedemptionInput>,
}

async fn post_sync(
    State(state): State<Shared>,
    Extension(member): Extension<Member>,
    Json(body): Json<SyncBody>,
) -> Response {
    let user_id = member.user_id;
    if body.cups.len() + body.redemptions.len() > MAX_ITEMS_PER_SYNC {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid payload" }))).into_response();
    }

    let sync_res: Result<Option<(Value, bool)>, sqlx::Error> = async {
        let mut tx = state.pool.begin().await?;
        // ล็อกแถวสมาชิกไว้ ให้การตัดคะแนนของคำขอที่ส่งมาพร้อมกันทำทีละคำขอ (กันคะแนนติดลบ)
        let exists: Option<(i32,)> = sqlx::query_as("SELECT 1 FROM users WHERE id = $1 FOR UPDATE")
            .bind(&user_id)
            .fetch_optional(&mut *tx)
            .await?;
        if exists.is_none() {
            tx.rollback().await.ok();
            return Ok(None);
        }

        let cup_results: Vec<Value> = body
            .cups
            .iter()
            .map(|cup| json!({ "id": cup.id, "status": "rejected", "reason": "machine-only" }))
            .collect();
        let mut redemption_results = Vec::with_capacity(body.redemptions.len());
        let mut changed = false;

        if !body.redemptions.is_empty() {
            let reward_rows: Vec<(String, String, i32)> =
                sqlx::query_as("SELECT id, name, points_required FROM rewards WHERE active")
                    .fetch_all(&mut *tx)
                    .await?;

            let (mut balance,): (i64,) = sqlx::query_as(
                r#"SELECT (COALESCE((SELECT SUM(points_earned) FROM cup_returns WHERE user_id = $1), 0)
                         - COALESCE((SELECT SUM(points_used)   FROM redemptions WHERE user_id = $1), 0))::bigint"#,
            )
            .bind(&user_id)
            .fetch_one(&mut *tx)
            .await?;

            let mut ordered = body.redemptions.clone();
            ordered.sort_by(|a, b| a.occurred_at.as_deref().unwrap_or("").cmp(b.occurred_at.as_deref().unwrap_or("")));

            for item in &ordered {
                let id = item.id.as_deref().unwrap_or("");
                if !valid_id(id, 64) {
                    redemption_results.push(json!({ "id": item.id, "status": "rejected", "reason": "invalid" }));
                    continue;
                }
                let dup: Option<(i32,)> = sqlx::query_as("SELECT 1 FROM redemptions WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
                if dup.is_some() {
                    redemption_results.push(json!({ "id": id, "status": "duplicate" }));
                    continue;
                }
                let reward_id = item.reward_id.as_deref().unwrap_or("");
                let Some((_, r_name, r_pts)) = reward_rows.iter().find(|(rid, _, _)| rid == reward_id) else {
                    redemption_results.push(json!({ "id": id, "status": "rejected", "reason": "not-found" }));
                    continue;
                };
                if i64::from(*r_pts) > balance {
                    redemption_results.push(json!({
                        "id": id,
                        "status": "rejected",
                        "reason": "insufficient",
                        "rewardName": r_name
                    }));
                    continue;
                }
                let epoch = parse_occurred_epoch(item.occurred_at.as_deref());
                let res = sqlx::query(
                    r#"INSERT INTO redemptions (id, user_id, reward_id, reward_name, points_used, occurred_at)
                       VALUES ($1, $2, $3, $4, $5, to_timestamp($6)) ON CONFLICT DO NOTHING"#,
                )
                .bind(id)
                .bind(&user_id)
                .bind(reward_id)
                .bind(r_name)
                .bind(*r_pts)
                .bind(epoch)
                .execute(&mut *tx)
                .await?;

                let inserted = res.rows_affected() > 0;
                if inserted {
                    balance -= i64::from(*r_pts);
                    changed = true;
                }
                redemption_results.push(json!({ "id": id, "status": if inserted { "inserted" } else { "duplicate" } }));
            }
        }

        tx.commit().await?;
        Ok(Some((json!({ "cups": cup_results, "redemptions": redemption_results }), changed)))
    }
    .await;

    match sync_res {
        Ok(None) => (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" }))).into_response(),
        Ok(Some((results, changed))) => {
            if changed {
                state.user_hub.notify_changed(&user_id);
            }
            match fetch_user_state(&state.pool, &user_id, &state.tz).await {
                Ok(user_state) => {
                    let mut res = Json(json!({ "results": results, "state": user_state })).into_response();
                    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                    res
                }
                Err(e) => db_err_response(e),
            }
        }
        Err(e) => db_err_response(e),
    }
}

/// โหมดสาธิต (ALLOW_DEMO_RESET=true): ล้างประวัติของสมาชิกที่เข้าสู่ระบบอยู่ แล้วใส่ข้อมูลตัวอย่างกลับ
async fn post_reset(State(state): State<Shared>, Extension(member): Extension<Member>) -> Response {
    if !state.allow_demo_reset {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "reset disabled" }))).into_response();
    }
    let user_id = member.user_id;

    let res: Result<(), sqlx::Error> = async {
        let mut tx = state.pool.begin().await?;
        sqlx::query("DELETE FROM cup_returns WHERE user_id = $1").bind(&user_id).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM redemptions WHERE user_id = $1").bind(&user_id).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM machine_sessions WHERE user_id = $1").bind(&user_id).execute(&mut *tx).await?;
        seed_history(&mut tx, &user_id).await?;
        tx.commit().await?;
        Ok(())
    }
    .await;

    if let Err(e) = res {
        return db_err_response(e);
    }
    state.user_hub.notify_changed(&user_id);
    match fetch_user_state(&state.pool, &user_id, &state.tz).await {
        Ok(user_state) => Json(json!({ "ok": true, "state": user_state })).into_response(),
        Err(e) => db_err_response(e),
    }
}

async fn user_stream(State(state): State<Shared>, Extension(member): Extension<Member>) -> Response {
    let user_id = member.user_id;
    let first = stream::once(async { Ok::<_, Infallible>(Event::default().event("connected").data(r#"{"ok":true}"#)) });
    let updates = BroadcastStream::new(state.user_hub.tx.subscribe()).filter_map(move |item| {
        let uid = user_id.clone();
        async move {
            match item {
                Ok(ev) if ev.user_id == uid || ev.user_id == "*" => {
                    Some(Ok::<_, Infallible>(Event::default().event(ev.event).data(ev.data)))
                }
                Ok(_) => None,
                Err(_) => Some(Ok::<_, Infallible>(
                    Event::default().event("data:changed").data(r#"{"lagged":true}"#),
                )),
            }
        }
    });
    let stream: std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>> = Box::pin(first.chain(updates));

    let mut res = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response();
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache, no-transform"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    res
}

// ---------- Machine API (ESP32 + QR Scanner: /api/machine/*) ----------

#[derive(Clone, Serialize)]
struct MachineInfo {
    id: String,
    name: String,
}

async fn require_machine(State(state): State<Shared>, mut req: Request, next: Next) -> Response {
    let id = req.headers().get("x-machine-id").and_then(|v| v.to_str().ok()).unwrap_or("");
    let key = req.headers().get("x-machine-key").and_then(|v| v.to_str().ok()).unwrap_or("");
    if !valid_id(id, 32) || key.len() < 16 {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "machine auth required" }))).into_response();
    }

    let row: Result<Option<(String, String, String)>, sqlx::Error> = sqlx::query_as(
        "UPDATE machines SET last_seen_at = now() WHERE id = $1 AND active AND key_hash IS NOT NULL RETURNING id, name, key_hash",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await;

    match row {
        Ok(Some((mid, mname, key_hash))) if constant_eq_hex(&key_hash, &sha256_hex(key)) => {
            req.extensions_mut().insert(MachineInfo { id: mid, name: mname });
            next.run(req).await
        }
        Ok(_) => (StatusCode::UNAUTHORIZED, Json(json!({ "error": "invalid machine credentials" }))).into_response(),
        Err(e) => db_err_response(e),
    }
}

async fn machine_heartbeat(Extension(machine): Extension<MachineInfo>) -> Response {
    Json(json!({ "ok": true, "machine": machine, "serverTime": now_ms() })).into_response()
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ScanBody {
    qr: String,
}

async fn machine_scan(
    State(state): State<Shared>,
    Extension(machine): Extension<MachineInfo>,
    Json(body): Json<ScanBody>,
) -> Response {
    let Some((user_id, token)) = parse_qr(&body.qr) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid qr", "message": "QR Code ไม่ใช่ของ CupCare" })),
        )
            .into_response();
    };

    let member: Option<(String, String)> = match sqlx::query_as("SELECT id, short_name FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_optional(&state.pool)
        .await
    {
        Ok(m) => m,
        Err(e) => return db_err_response(e),
    };
    let Some((uid, short_name)) = member else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "unknown member", "message": "ไม่พบสมาชิก" })),
        )
            .into_response();
    };

    let session_id = format!("QR-{uid}-{token}");

    // QR ต้องสร้างจากรหัสลับ QR ของสมาชิกคนนี้ และยังไม่เกิน 3 นาที — ยกเว้นเครื่องเดิมส่งคำขอซ้ำ (มีรายการอยู่แล้ว)
    let already_scanned: Option<(i32,)> = match sqlx::query_as("SELECT 1 FROM machine_sessions WHERE id = $1")
        .bind(&session_id)
        .fetch_optional(&state.pool)
        .await
    {
        Ok(r) => r,
        Err(e) => return db_err_response(e),
    };
    if already_scanned.is_none() {
        match member::qr_token_valid(&state.pool, &uid, token).await {
            Ok(true) => {}
            Ok(false) => {
                return (
                    StatusCode::GONE,
                    Json(json!({ "error": "qr expired", "message": "QR Code หมดอายุหรือไม่ถูกต้อง กรุณาสร้างใหม่" })),
                )
                    .into_response();
            }
            Err(e) => return db_err_response(e),
        }
    }

    let inserted = match sqlx::query(
        r#"INSERT INTO machine_sessions (id, user_id, token, machine_id) VALUES ($1, $2, $3, $4)
           ON CONFLICT (user_id, token) DO NOTHING"#,
    )
    .bind(&session_id)
    .bind(&uid)
    .bind(token)
    .bind(&machine.id)
    .execute(&state.pool)
    .await
    {
        Ok(r) => r.rows_affected() > 0,
        Err(e) => return db_err_response(e),
    };

    if !inserted {
        let prev: Option<(String, String)> =
            match sqlx::query_as("SELECT machine_id, status FROM machine_sessions WHERE id = $1")
                .bind(&session_id)
                .fetch_optional(&state.pool)
                .await
            {
                Ok(p) => p,
                Err(e) => return db_err_response(e),
            };
        let reusable = prev.is_some_and(|(mid, st)| st == "verified" && mid == machine.id);
        if !reusable {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": "qr already used", "message": "QR Code นี้ใช้ไปแล้ว กรุณาสร้างใหม่" })),
            )
                .into_response();
        }
    }

    state.user_hub.notify_session(
        &uid,
        json!({
            "token": token,
            "sessionId": session_id,
            "status": "verified",
            "machineId": machine.id,
            "machineName": machine.name,
        }),
    );

    Json(json!({
        "ok": true,
        "sessionId": session_id,
        "member": { "id": uid, "shortName": short_name }
    }))
    .into_response()
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct CompleteBody {
    session_id: String,
    quantity: i64,
}

enum CompleteOutcome {
    NotFound,
    Duplicate(i32),
    InvalidStatus(String),
    Completed { user_id: String, token: String, points: i32 },
}

async fn machine_complete(
    State(state): State<Shared>,
    Extension(machine): Extension<MachineInfo>,
    Json(body): Json<CompleteBody>,
) -> Response {
    if !valid_machine_session_id(&body.session_id) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid sessionId" }))).into_response();
    }
    if !(1..=i64::from(MAX_CUPS_PER_SESSION)).contains(&body.quantity) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid quantity" }))).into_response();
    }
    let qty = body.quantity as i32;

    let outcome: Result<CompleteOutcome, sqlx::Error> = async {
        let mut tx = state.pool.begin().await?;
        let row: Option<(String, String, String, Option<i32>)> = sqlx::query_as(
            "SELECT user_id, token, status, quantity FROM machine_sessions WHERE id = $1 AND machine_id = $2 FOR UPDATE",
        )
        .bind(&body.session_id)
        .bind(&machine.id)
        .fetch_optional(&mut *tx)
        .await?;

        let Some((user_id, token, status, prev_qty)) = row else {
            tx.rollback().await.ok();
            return Ok(CompleteOutcome::NotFound);
        };
        if status == "completed" {
            tx.rollback().await.ok();
            return Ok(CompleteOutcome::Duplicate(prev_qty.unwrap_or(qty)));
        }
        if status != "verified" {
            tx.rollback().await.ok();
            return Ok(CompleteOutcome::InvalidStatus(status));
        }

        let points = qty * POINTS_PER_CUP;
        let cup_id = random_cup_id();
        sqlx::query(
            r#"INSERT INTO cup_returns (id, session_id, user_id, machine_id, quantity, points_earned, occurred_at)
               VALUES ($1, $2, $3, $4, $5, $6, now()) ON CONFLICT DO NOTHING"#,
        )
        .bind(&cup_id)
        .bind(&body.session_id)
        .bind(&user_id)
        .bind(&machine.id)
        .bind(qty)
        .bind(points)
        .execute(&mut *tx)
        .await?;

        sqlx::query("UPDATE machine_sessions SET status = 'completed', quantity = $2, finished_at = now() WHERE id = $1")
            .bind(&body.session_id)
            .bind(qty)
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;
        Ok(CompleteOutcome::Completed { user_id, token, points })
    }
    .await;

    match outcome {
        Ok(CompleteOutcome::NotFound) => (StatusCode::NOT_FOUND, Json(json!({ "error": "session not found" }))).into_response(),
        Ok(CompleteOutcome::Duplicate(q)) => {
            Json(json!({ "ok": true, "duplicate": true, "quantity": q, "points": q * POINTS_PER_CUP })).into_response()
        }
        Ok(CompleteOutcome::InvalidStatus(st)) => {
            (StatusCode::CONFLICT, Json(json!({ "error": format!("session {st}") }))).into_response()
        }
        Ok(CompleteOutcome::Completed { user_id, token, points }) => {
            state.user_hub.notify_session(
                &user_id,
                json!({
                    "token": token,
                    "sessionId": body.session_id,
                    "status": "completed",
                    "quantity": qty,
                    "pointsEarned": points,
                    "machineId": machine.id,
                    "machineName": machine.name,
                }),
            );
            state.user_hub.notify_changed(&user_id);
            Json(json!({ "ok": true, "duplicate": false, "quantity": qty, "points": points })).into_response()
        }
        Err(e) => db_err_response(e),
    }
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct CancelBody {
    session_id: String,
}

async fn machine_cancel(
    State(state): State<Shared>,
    Extension(machine): Extension<MachineInfo>,
    Json(body): Json<CancelBody>,
) -> Response {
    let row: Result<Option<(String, String)>, sqlx::Error> = sqlx::query_as(
        r#"UPDATE machine_sessions SET status = 'cancelled', finished_at = now()
            WHERE id = $1 AND machine_id = $2 AND status = 'verified'
            RETURNING user_id, token"#,
    )
    .bind(&body.session_id)
    .bind(&machine.id)
    .fetch_optional(&state.pool)
    .await;

    match row {
        Ok(Some((user_id, token))) => {
            state.user_hub.notify_session(
                &user_id,
                json!({
                    "token": token,
                    "sessionId": body.session_id,
                    "status": "cancelled",
                    "machineId": machine.id,
                }),
            );
            Json(json!({ "ok": true, "cancelled": true })).into_response()
        }
        Ok(None) => Json(json!({ "ok": true, "cancelled": false })).into_response(),
        Err(e) => db_err_response(e),
    }
}

// ---------- Router Builders ----------

/// หน้าเว็บกับ API อยู่โดเมนเดียวกัน: ไม่ต้องตั้ง CORS_ORIGIN
/// หน้าเว็บแยกโดเมน (เช่น Cloudflare Pages): ตั้ง CORS_ORIGIN=https://cupcare.example.com เพื่อให้ส่งคุกกี้สมาชิกข้ามโดเมนได้
/// (อนุญาตทุก origin จะไม่ส่งคุกกี้ — เว็บอื่นจึงอ่านข้อมูลสมาชิกแทนผู้ใช้ไม่ได้)
pub fn cors_layer() -> CorsLayer {
    let origins: Vec<HeaderValue> = std::env::var("CORS_ORIGIN")
        .unwrap_or_default()
        .split(',')
        .filter(|s| !s.trim().is_empty())
        .filter_map(|s| HeaderValue::from_str(s.trim()).ok())
        .collect();

    let layer = CorsLayer::new()
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([header::CONTENT_TYPE, header::ACCEPT, header::CACHE_CONTROL]);
    if origins.is_empty() {
        layer.allow_origin(AllowOrigin::any())
    } else {
        layer.allow_origin(AllowOrigin::list(origins)).allow_credentials(true)
    }
}

pub fn user_routes(state: Shared) -> Router<Shared> {
    Router::new()
        .route("/state", get(get_state))
        .route("/sync", post(post_sync))
        .route("/reset", post(post_reset))
        .route("/stream", get(user_stream))
        .route_layer(middleware::from_fn_with_state(state, member::require_member))
        .layer(cors_layer())
}

pub fn machine_routes(state: Shared) -> Router<Shared> {
    Router::new()
        .route("/heartbeat", post(machine_heartbeat))
        .route("/scan", post(machine_scan))
        .route("/complete", post(machine_complete))
        .route("/cancel", post(machine_cancel))
        .route_layer(middleware::from_fn_with_state(state, require_machine))
}
