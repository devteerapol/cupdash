// API ของแดชบอร์ด (อ่านอย่างเดียว) — คำนวณทุกอย่างในฐานข้อมูลแล้วส่ง JSON ก้อนเดียวต่อหน้าจอ
use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::FromRow;

use crate::Shared;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/overview", get(overview))
        .route("/activity", get(activity))
        .route("/members", get(members))
}

/// error จากฐานข้อมูล -> 503 พร้อมข้อความสั้น ๆ (รายละเอียดอยู่ใน log)
pub struct ApiError(sqlx::Error);

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        Self(e)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        tracing::error!("[api] {}", self.0);
        (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": "database unavailable" }))).into_response()
    }
}

type ApiResult<T> = Result<Json<T>, ApiError>;

pub async fn health(State(state): State<Shared>) -> Response {
    match sqlx::query("SELECT 1").execute(&state.pool).await {
        Ok(_) => Json(json!({ "ok": true, "db": "up" })).into_response(),
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "ok": false, "db": "down", "error": e.to_string() })))
            .into_response(),
    }
}

// ---------- /api/overview ----------

#[derive(Deserialize)]
pub struct RangeQuery {
    days: Option<i32>,
}

#[derive(Serialize, FromRow)]
struct Totals {
    members: i64,
    active_members: i64,
    active_members_prev: i64,
    cups: i64,
    cups_prev: i64,
    sessions: i64,
    sessions_prev: i64,
    points_redeemed: i64,
    points_redeemed_prev: i64,
    redemptions: i64,
    cups_all_time: i64,
    points_outstanding: i64,
    cups_today: i64,
    sessions_today: i64,
}

#[derive(Serialize, FromRow)]
struct DayPoint {
    day: String,
    cups: i64,
    sessions: i64,
    redeemed: i64,
}

#[derive(Serialize, FromRow)]
struct HeatCell {
    dow: i32,
    hour: i32,
    cups: i64,
}

#[derive(Serialize, FromRow)]
struct MachineRow {
    machine_id: String,
    cups: i64,
    sessions: i64,
    last_at: Option<i64>,
}

#[derive(Serialize, FromRow)]
struct RewardRow {
    reward_name: String,
    times: i64,
    points: i64,
}

#[derive(Serialize, FromRow)]
struct TierRow {
    tier: String,
    members: i64,
}

#[derive(Serialize)]
struct Overview {
    days: i32,
    totals: Totals,
    series: Vec<DayPoint>,
    heatmap: Vec<HeatCell>,
    machines: Vec<MachineRow>,
    rewards: Vec<RewardRow>,
    tiers: Vec<TierRow>,
}

async fn overview(State(state): State<Shared>, Query(q): Query<RangeQuery>) -> ApiResult<Overview> {
    let days = q.days.unwrap_or(30).clamp(1, 365);
    let tz = state.tz.as_str();
    let pool = &state.pool;

    // ช่วงปัจจุบัน = N วันล่าสุด (นับตามวันในเขตเวลาไทย รวมวันนี้), ช่วงก่อนหน้า = N วันก่อนนั้น
    let totals = sqlx::query_as::<_, Totals>(
        r#"WITH b AS (
             SELECT ((now() AT TIME ZONE $1)::date - ($2 - 1)) AS cur_start,
                    ((now() AT TIME ZONE $1)::date - ($2 * 2 - 1)) AS prev_start,
                    (now() AT TIME ZONE $1)::date AS today
           ), c AS (
             SELECT (occurred_at AT TIME ZONE $1)::date AS d, user_id, quantity, points_earned FROM cup_returns
           ), r AS (
             SELECT (occurred_at AT TIME ZONE $1)::date AS d, user_id, points_used FROM redemptions
           )
           SELECT
             (SELECT count(*) FROM users) AS members,
             (SELECT count(DISTINCT user_id) FROM c, b WHERE d >= cur_start) AS active_members,
             (SELECT count(DISTINCT user_id) FROM c, b WHERE d >= prev_start AND d < cur_start) AS active_members_prev,
             (SELECT COALESCE(sum(quantity), 0)::bigint FROM c, b WHERE d >= cur_start) AS cups,
             (SELECT COALESCE(sum(quantity), 0)::bigint FROM c, b WHERE d >= prev_start AND d < cur_start) AS cups_prev,
             (SELECT count(*) FROM c, b WHERE d >= cur_start) AS sessions,
             (SELECT count(*) FROM c, b WHERE d >= prev_start AND d < cur_start) AS sessions_prev,
             (SELECT COALESCE(sum(points_used), 0)::bigint FROM r, b WHERE d >= cur_start) AS points_redeemed,
             (SELECT COALESCE(sum(points_used), 0)::bigint FROM r, b WHERE d >= prev_start AND d < cur_start) AS points_redeemed_prev,
             (SELECT count(*) FROM r, b WHERE d >= cur_start) AS redemptions,
             (SELECT COALESCE(sum(quantity), 0)::bigint FROM c) AS cups_all_time,
             ((SELECT COALESCE(sum(points_earned), 0) FROM c) - (SELECT COALESCE(sum(points_used), 0) FROM r))::bigint AS points_outstanding,
             (SELECT COALESCE(sum(quantity), 0)::bigint FROM c, b WHERE d = today) AS cups_today,
             (SELECT count(*) FROM c, b WHERE d = today) AS sessions_today"#,
    )
    .bind(tz)
    .bind(days)
    .fetch_one(pool);

    let series = sqlx::query_as::<_, DayPoint>(
        r#"WITH days AS (
             SELECT generate_series((now() AT TIME ZONE $1)::date - ($2 - 1), (now() AT TIME ZONE $1)::date, interval '1 day')::date AS d
           ), c AS (
             SELECT (occurred_at AT TIME ZONE $1)::date AS d, sum(quantity)::bigint AS cups, count(*) AS sessions
               FROM cup_returns GROUP BY 1
           ), r AS (
             SELECT (occurred_at AT TIME ZONE $1)::date AS d, sum(points_used)::bigint AS redeemed
               FROM redemptions GROUP BY 1
           )
           SELECT to_char(days.d, 'YYYY-MM-DD') AS day,
                  COALESCE(c.cups, 0)::bigint AS cups, COALESCE(c.sessions, 0)::bigint AS sessions,
                  COALESCE(r.redeemed, 0)::bigint AS redeemed
             FROM days LEFT JOIN c ON c.d = days.d LEFT JOIN r ON r.d = days.d
            ORDER BY days.d"#,
    )
    .bind(tz)
    .bind(days)
    .fetch_all(pool);

    let heatmap = sqlx::query_as::<_, HeatCell>(
        r#"SELECT extract(isodow FROM occurred_at AT TIME ZONE $1)::int AS dow,
                  extract(hour FROM occurred_at AT TIME ZONE $1)::int AS hour,
                  sum(quantity)::bigint AS cups
             FROM cup_returns
            WHERE (occurred_at AT TIME ZONE $1)::date > (now() AT TIME ZONE $1)::date - $2
            GROUP BY 1, 2"#,
    )
    .bind(tz)
    .bind(days)
    .fetch_all(pool);

    let machines = sqlx::query_as::<_, MachineRow>(
        r#"SELECT machine_id,
                  COALESCE(sum(quantity) FILTER (WHERE (occurred_at AT TIME ZONE $1)::date > (now() AT TIME ZONE $1)::date - $2), 0)::bigint AS cups,
                  count(*) FILTER (WHERE (occurred_at AT TIME ZONE $1)::date > (now() AT TIME ZONE $1)::date - $2) AS sessions,
                  (extract(epoch FROM max(occurred_at)) * 1000)::bigint AS last_at
             FROM cup_returns GROUP BY machine_id ORDER BY cups DESC, machine_id"#,
    )
    .bind(tz)
    .bind(days)
    .fetch_all(pool);

    let rewards = sqlx::query_as::<_, RewardRow>(
        r#"SELECT reward_name, count(*) AS times, sum(points_used)::bigint AS points
             FROM redemptions
            WHERE (occurred_at AT TIME ZONE $1)::date > (now() AT TIME ZONE $1)::date - $2
            GROUP BY reward_name ORDER BY times DESC, points DESC LIMIT 6"#,
    )
    .bind(tz)
    .bind(days)
    .fetch_all(pool);

    // เกณฑ์เดียวกับแอปผู้ใช้ (src/utils/memberTier.js): Bronze 0+, Silver 20+, Gold 50+ จากคะแนนที่ได้รับทั้งหมด
    let tiers = sqlx::query_as::<_, TierRow>(
        r#"SELECT CASE WHEN earned >= 50 THEN 'gold' WHEN earned >= 20 THEN 'silver' ELSE 'bronze' END AS tier,
                  count(*) AS members
             FROM (SELECT u.id, COALESCE(sum(c.points_earned), 0) AS earned
                     FROM users u LEFT JOIN cup_returns c ON c.user_id = u.id GROUP BY u.id) t
            GROUP BY 1"#,
    )
    .fetch_all(pool);

    let (totals, series, heatmap, machines, rewards, tiers) =
        tokio::try_join!(totals, series, heatmap, machines, rewards, tiers)?;

    Ok(Json(Overview { days, totals, series, heatmap, machines, rewards, tiers }))
}

// ---------- /api/activity ----------

#[derive(Deserialize)]
pub struct LimitQuery {
    limit: Option<i64>,
}

#[derive(Serialize, FromRow)]
struct ActivityRow {
    kind: String,
    id: String,
    user_id: String,
    user_name: String,
    quantity: i64,
    points: i64,
    detail: String,
    at: i64,
}

async fn activity(State(state): State<Shared>, Query(q): Query<LimitQuery>) -> ApiResult<Vec<ActivityRow>> {
    let limit = q.limit.unwrap_or(30).clamp(1, 200);
    let rows = sqlx::query_as::<_, ActivityRow>(
        r#"SELECT * FROM (
             SELECT 'cup' AS kind, c.id, c.user_id, u.name AS user_name, c.quantity::bigint AS quantity,
                    c.points_earned::bigint AS points, c.machine_id AS detail,
                    (extract(epoch FROM c.occurred_at) * 1000)::bigint AS at
               FROM cup_returns c JOIN users u ON u.id = c.user_id
             UNION ALL
             SELECT 'redeem', r.id, r.user_id, u.name, 1::bigint, r.points_used::bigint, r.reward_name,
                    (extract(epoch FROM r.occurred_at) * 1000)::bigint
               FROM redemptions r JOIN users u ON u.id = r.user_id
           ) t ORDER BY at DESC, id DESC LIMIT $1"#,
    )
    .bind(limit)
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(rows))
}

// ---------- /api/members ----------

#[derive(Deserialize)]
pub struct MembersQuery {
    q: Option<String>,
}

#[derive(Serialize, FromRow)]
struct MemberRow {
    id: String,
    name: String,
    phone: Option<String>,
    member_since: String,
    cups: i64,
    sessions: i64,
    earned: i64,
    redeemed: i64,
    last_at: Option<i64>,
}

async fn members(State(state): State<Shared>, Query(q): Query<MembersQuery>) -> ApiResult<Vec<MemberRow>> {
    let search = q.q.unwrap_or_default().trim().chars().take(64).collect::<String>();
    let rows = sqlx::query_as::<_, MemberRow>(
        r#"SELECT u.id, u.name, u.phone, to_char(u.member_since, 'YYYY-MM-DD') AS member_since,
                  COALESCE(c.cups, 0)::bigint AS cups, COALESCE(c.sessions, 0)::bigint AS sessions,
                  COALESCE(c.earned, 0)::bigint AS earned, COALESCE(r.used, 0)::bigint AS redeemed,
                  (extract(epoch FROM GREATEST(c.last_at, r.last_at)) * 1000)::bigint AS last_at
             FROM users u
             LEFT JOIN (SELECT user_id, sum(quantity) AS cups, count(*) AS sessions, sum(points_earned) AS earned,
                               max(occurred_at) AS last_at
                          FROM cup_returns GROUP BY user_id) c ON c.user_id = u.id
             LEFT JOIN (SELECT user_id, sum(points_used) AS used, max(occurred_at) AS last_at
                          FROM redemptions GROUP BY user_id) r ON r.user_id = u.id
            WHERE $1 = '' OR u.id ILIKE '%' || $1 || '%' OR u.name ILIKE '%' || $1 || '%'
                  OR COALESCE(u.phone, '') ILIKE '%' || $1 || '%'
            ORDER BY earned DESC, u.id
            LIMIT 500"#,
    )
    .bind(search)
    .fetch_all(&state.pool)
    .await?;
    Ok(Json(rows))
}
