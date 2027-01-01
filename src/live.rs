//! Live updates over one WebSocket: dashboard changes and pushed metrics.
//!
//! The classic pages send `{"subscribe": channel}` or `{"unsubscribe": channel}`. The dashboard
//! frontend speaks the Centrifugo JSON protocol: numbered commands, one to a line, and channels
//! such as `default/grafana/dashboard/uid/<uid>`. Channels are `dashboard/<uid>` and
//! `stream/<name>`, `plugin/testdata/<stream>` and `ds/<uid>/sim/<type>/<pace>hz`, always of the org the socket was opened in.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, LazyLock, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{
        Path, Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade, rejection::WebSocketUpgradeRejection},
    },
    http::{HeaderMap, StatusCode, header},
    response::Response,
    routing::{get, post},
};
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use sqlx::{
    PgPool,
    postgres::{PgListener, PgPoolOptions},
};
use tokio::{
    sync::{OnceCell, broadcast, mpsc},
    task::JoinSet,
};

use crate::{AppState, error::Error, session, session::Session};

mod lines;
mod plugin;
pub mod relay;
mod tail;

const DEFAULT_CONNECTIONS: usize = 100;
const DEFAULT_QUEUE_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_MESSAGE_BYTES: usize = 64 << 10;
const MAX_CHANNELS: usize = 100;
/// How often an idle socket is pinged and its right to stay open checked again.
const HEARTBEAT: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct Event {
    org_id: i64,
    channel: String,
    data: Value,
}

#[derive(Clone)]
struct Hub {
    events: broadcast::Sender<Event>,
    listening: Arc<OnceCell<()>>,
    open: Arc<AtomicUsize>,
    /// Where pushed messages go instead, when servers share them through Redis or NATS.
    relay: Option<mpsc::Sender<String>>,
}

pub fn router() -> Router<AppState> {
    let events = broadcast::channel(256).0;
    let relayed = events.clone();
    let relay = relay::configured().map(|config| relay::start(config, move |body| deliver(&relayed, body)));
    let hub = Hub {
        events,
        listening: Arc::default(),
        open: Arc::default(),
        relay,
    };
    Router::new()
        .route("/api/live/ws", get(connect))
        .route("/api/live/push/{stream}", post(push).get(push_socket))
        .route("/api/live/publish", post(publish))
        .route("/api/live/list", get(listed))
        .layer(Extension(hub))
}

impl Hub {
    /// One of the allowed connections and the largest message it may send.
    async fn admit(&self, pool: &PgPool) -> Result<(Slot, usize), Error> {
        let limit = number(pool, "live.max_connections", DEFAULT_CONNECTIONS).await?;
        if limit == 0 {
            return Err(Error::new(StatusCode::NOT_FOUND, "Live is switched off"));
        }
        let slot = Slot(self.open.clone());
        if self.open.fetch_add(1, Ordering::SeqCst) >= limit {
            return Err(Error::new(StatusCode::TOO_MANY_REQUESTS, "Too many live connections"));
        }
        Ok((
            slot,
            number(pool, "live.message_size_limit", DEFAULT_MESSAGE_BYTES).await?,
        ))
    }

    /// Starts relaying database notifications, once, on a connection of its own.
    async fn listen(&self, pool: &PgPool) -> Result<(), Error> {
        self.listening
            .get_or_try_init(|| async {
                let own = PgPoolOptions::new()
                    .max_connections(1)
                    .connect_lazy_with(pool.connect_options().as_ref().clone());
                let mut listener = PgListener::connect_with(&own).await?;
                listener.listen("zenith_live").await?;
                let events = self.events.clone();
                tokio::spawn(async move {
                    loop {
                        // The listener reconnects by itself, so an error is only worth a pause.
                        let Ok(notice) = listener.recv().await else {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            continue;
                        };
                        let Ok(data) = serde_json::from_str::<Value>(notice.payload()) else {
                            continue;
                        };
                        let (Some(org_id), Some(uid)) = (data["org"].as_i64(), data["uid"].as_str()) else {
                            continue;
                        };
                        let channel = format!("dashboard/{uid}");
                        let _ = events.send(Event { org_id, channel, data });
                    }
                });
                Ok::<_, sqlx::Error>(())
            })
            .await?;
        Ok(())
    }
}

/// Who is on the other end, kept to check again while the socket stays open.
struct Viewer {
    pool: PgPool,
    org_id: i64,
    account_id: i64,
    is_admin: bool,
    token: Option<Vec<u8>>,
}

impl Viewer {
    fn new(pool: PgPool, me: Session, headers: &HeaderMap) -> Self {
        // The session already accepted the token, this only remembers which one it was.
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()?.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, token)| session::token_hash(token.trim()));
        Self {
            pool,
            org_id: me.org_id,
            account_id: me.account_id,
            is_admin: me.is_admin,
            token,
        }
    }

    /// The org role the viewer has now, or nothing once they may no longer be here.
    async fn role(&self) -> Option<String> {
        sqlx::query_scalar(
            "SELECT CASE WHEN $3 THEN 'Admin' ELSE m.role END FROM account a
             LEFT JOIN org_member m ON m.account_id = a.id AND m.org_id = $1
             WHERE a.id = $2 AND NOT (a.is_disabled) AND ($3 OR m.role IS NOT NULL)
             AND ($4::bytea IS NULL OR EXISTS (SELECT 1 FROM service_token t WHERE t.token_hash = $4
                  AND (t.expires_at IS NULL OR t.expires_at > now())))",
        )
        .bind(self.org_id)
        .bind(self.account_id)
        .bind(self.is_admin)
        .bind(&self.token)
        .fetch_optional(&self.pool)
        .await
        .ok()
        .flatten()
    }

    /// Whether the org took the action from the role. An error counts as taken.
    async fn lost(&self, role: &str, action: &str) -> bool {
        sqlx::query_scalar("SELECT role_removed($1, $2, $3, ARRAY[$4])")
            .bind(self.org_id)
            .bind(role)
            .bind(self.account_id)
            .bind(action)
            .fetch_one(&self.pool)
            .await
            .unwrap_or(true)
    }

    /// A simulation or a log tail is for those who may query its data source.
    async fn may_stream(&self, role: &str, channel: &str) -> bool {
        let (uid, kinds): (&str, &[&str]) = match tail::uid(channel) {
            Some(uid) => (uid, &["loki"]),
            None => match crate::data::sim_channel(channel) {
                Some((uid, _)) => (uid, &["testdata", "grafana-testdata-datasource"]),
                None => return false,
            },
        };
        let source: Result<bool, _> = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM data_source WHERE org_id = $1 AND uid = $2 AND kind = ANY($3))",
        )
        .bind(self.org_id)
        .bind(uid)
        .bind(kinds)
        .fetch_one(&self.pool)
        .await;
        let query = json!({ "datasource": { "uid": uid } });
        source.unwrap_or(false)
            && crate::access::require_sources(&self.pool, self.org_id, self.account_id, role, &[query])
                .await
                .is_ok()
    }

    /// Whether the channel may be read now. A dashboard follows its folder permissions.
    async fn may_read(&self, role: &str, channel: &str, deleted: bool) -> bool {
        match channel.split_once('/') {
            Some(("stream", path)) => path.split('/').next().is_some_and(valid_stream),
            Some(("plugin", _)) => plugin::known(channel),
            Some(("ds", _)) => self.may_stream(role, channel).await,
            Some(("dashboard", _)) if deleted => true,
            Some(("dashboard", uid)) => sqlx::query_scalar(
                "SELECT access_level(id, folder_id, $3, $4) > 0 FROM dashboard WHERE org_id = $1 AND uid = $2",
            )
            .bind(self.org_id)
            .bind(uid)
            .bind(self.account_id)
            .bind(role)
            .fetch_optional(&self.pool)
            .await
            .ok()
            .flatten()
            .unwrap_or(false),
            _ => false,
        }
    }
}

fn valid_stream(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

async fn number(pool: &PgPool, key: &str, default: usize) -> Result<usize, Error> {
    let value: Option<String> = sqlx::query_scalar("SELECT value FROM server_setting WHERE key = $1")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(value.and_then(|value| value.parse().ok()).unwrap_or(default))
}

/// Holds one of the allowed connections until dropped.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn connect(
    me: Session,
    State(pool): State<PgPool>,
    Extension(hub): Extension<Hub>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response, Error> {
    let (slot, bytes) = hub.admit(&pool).await?;
    hub.listen(&pool).await?;
    let viewer = Viewer::new(pool, me, &headers);
    let queue = number(&viewer.pool, "live.client_queue_max_size", DEFAULT_QUEUE_BYTES).await?;
    let events = hub.events.subscribe();
    Ok(upgrade
        .max_message_size(bytes)
        .on_upgrade(move |socket| serve(socket, viewer, events, queue, slot)))
}

/// What waits to be written to one client, limited in bytes so that a client that stops
/// reading is dropped instead of filling memory.
struct Outbox {
    queue: mpsc::UnboundedSender<Message>,
    waiting: Arc<AtomicUsize>,
    limit: usize,
}

impl Outbox {
    /// False once the client is too far behind or its socket is gone.
    fn put(&self, message: Message) -> bool {
        let size = size(&message);
        self.waiting.fetch_add(size, Ordering::SeqCst) + size <= self.limit && self.queue.send(message).is_ok()
    }

    fn send(&self, value: Value) -> bool {
        self.put(Message::Text(value.to_string().into()))
    }
}

fn size(message: &Message) -> usize {
    match message {
        Message::Text(text) => text.len(),
        _ => 0,
    }
}

async fn serve(socket: WebSocket, viewer: Viewer, mut events: broadcast::Receiver<Event>, limit: usize, _slot: Slot) {
    let (mut sink, mut socket) = socket.split();
    let (queue, mut queued) = mpsc::unbounded_channel::<Message>();
    let waiting = Arc::new(AtomicUsize::new(0));
    let written = waiting.clone();
    // Writing has a task of its own, so a slow client does not stop the queue from being counted.
    let mut writer = JoinSet::new();
    writer.spawn(async move {
        while let Some(message) = queued.recv().await {
            let bytes = size(&message);
            if sink.send(message).await.is_err() {
                return;
            }
            written.fetch_sub(bytes, Ordering::SeqCst);
        }
    });
    let outbox = Outbox { queue, waiting, limit };
    // The channel as the client named it, and as events name it.
    let mut channels: HashMap<String, String> = HashMap::new();
    // Set once the client opens with a numbered `connect`.
    let mut framed = false;
    let mut beat = tokio::time::interval(HEARTBEAT);
    let mut feed = plugin::Feed::default();
    let mut pace = tokio::time::interval(Duration::from_millis(plugin::TICK));
    pace.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut tails: HashMap<String, tail::Tail> = HashMap::new();
    let mut follow = tokio::time::interval(Duration::from_secs(1));
    follow.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            message = socket.next() => {
                let text = match message {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                    Some(Ok(_)) => continue,
                };
                for line in text.lines() {
                    let request: Value = serde_json::from_str(line).unwrap_or_default();
                    let reply = match request["id"].as_u64() {
                        Some(id) => {
                            framed = true;
                            command(&viewer, &mut channels, id, &request).await
                        }
                        // An empty command answers a ping.
                        None if framed => Some(Value::Null),
                        None => plain(&viewer, &mut channels, &request).await,
                    };
                    // Nothing back means the client may no longer be here.
                    let Some(reply) = reply else { return };
                    let sent = &request["subscribe"];
                    if let Some(client) = sent["channel"].as_str()
                        && let Some(uid) = channels.get(client).and_then(|internal| tail::uid(internal))
                        && let Some(tail) = tail::Tail::new(uid, &sent["data"])
                    {
                        tails.insert(client.to_owned(), tail);
                    }
                    tails.retain(|client, _| channels.contains_key(client));
                    if !reply.is_null() && !outbox.send(reply) {
                        return;
                    }
                }
            }
            event = events.recv() => {
                let event = match event {
                    Ok(event) => event,
                    // A slow reader misses messages, it does not lose the socket.
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return,
                };
                let wanted: Vec<&String> = channels
                    .iter()
                    .filter(|(_, internal)| reaches(&event, internal))
                    .map(|(client, _)| client)
                    .collect();
                if event.org_id != viewer.org_id || wanted.is_empty() {
                    continue;
                }
                let Some(role) = viewer.role().await else { return };
                let deleted = event.data["action"] == "delete";
                if !viewer.may_read(&role, &event.channel, deleted).await {
                    continue;
                }
                for channel in wanted {
                    let message = match framed {
                        true => json!({ "push": { "channel": channel, "pub": { "data": shaped(&event) } } }),
                        false => json!({ "channel": channel, "data": event.data }),
                    };
                    if !outbox.send(message) {
                        return;
                    }
                }
            }
            _ = pace.tick(), if channels.values().any(|internal| plugin::known(internal)) => {
                let now = chrono::Utc::now().timestamp_millis();
                for (internal, data) in feed.due(viewer.org_id, channels.values(), now) {
                    for (client, _) in channels.iter().filter(|(_, wanted)| *wanted == internal) {
                        let message = match framed {
                            true => json!({ "push": { "channel": client, "pub": { "data": data } } }),
                            false => json!({ "channel": client, "data": data }),
                        };
                        if !outbox.send(message) {
                            return;
                        }
                    }
                }
            }
            _ = follow.tick(), if !tails.is_empty() => {
                let Some(role) = viewer.role().await else { return };
                for (client, tail) in &mut tails {
                    let Some(internal) = channels.get(client) else { continue };
                    if !viewer.may_read(&role, internal, false).await {
                        continue;
                    }
                    let asked = tokio::time::timeout(Duration::from_secs(5), tail.due(&viewer.pool, viewer.org_id));
                    let Ok(Some(data)) = asked.await else { continue };
                    if !outbox.send(json!({ "push": { "channel": client, "pub": { "data": data } } })) {
                        return;
                    }
                }
            }
            _ = beat.tick() => {
                // The protocol's own ping is an empty reply.
                let alive = outbox.put(Message::Ping(Bytes::new())) && (!framed || outbox.send(json!({})));
                if viewer.role().await.is_none() || !alive {
                    return;
                }
            }
        }
    }
}

/// Subscribes if the viewer may read the channel. Nothing once they may no longer be here.
async fn join(viewer: &Viewer, channels: &mut HashMap<String, String>, client: &str, internal: String) -> Option<bool> {
    let role = viewer.role().await?;
    let may = channels.len() < MAX_CHANNELS && viewer.may_read(&role, &internal, false).await;
    if may {
        channels.insert(client.to_owned(), internal);
    }
    Some(may)
}

/// A request of the classic pages.
async fn plain(viewer: &Viewer, channels: &mut HashMap<String, String>, request: &Value) -> Option<Value> {
    if let Some(channel) = request["unsubscribe"].as_str() {
        channels.remove(channel);
        return Some(Value::Null);
    }
    let Some(channel) = request["subscribe"].as_str() else {
        return Some(Value::Null);
    };
    Some(match join(viewer, channels, channel, channel.to_owned()).await? {
        true => json!({ "channel": channel, "subscribed": true }),
        false => json!({ "channel": channel, "error": "Not found" }),
    })
}

/// `<namespace>/<scope>/...` as events name it.
fn internal(channel: &str) -> Option<String> {
    let (_, rest) = channel.split_once('/')?;
    if let Some(uid) = rest.strip_prefix("grafana/dashboard/uid/") {
        return Some(format!("dashboard/{uid}"));
    }
    (rest.starts_with("stream/") || plugin::known(rest) || tail::uid(rest).is_some()).then(|| rest.to_owned())
}

/// Whether an event is for a subscription. What is published to a whole stream, unless it is raw
/// text, is for those of its paths too.
fn reaches(event: &Event, wanted: &str) -> bool {
    if wanted == event.channel {
        return true;
    }
    let whole = event.channel.starts_with("stream/") && event.channel.matches('/').count() == 1;
    let below = wanted
        .strip_prefix(&event.channel)
        .is_some_and(|rest| rest.starts_with('/'));
    whole && below && !event.data.is_string()
}

/// One numbered command of the Centrifugo protocol.
async fn command(viewer: &Viewer, channels: &mut HashMap<String, String>, id: u64, request: &Value) -> Option<Value> {
    let denied = json!({ "id": id, "error": { "code": 103, "message": "permission denied" } });
    let channel = |name: &str| request[name]["channel"].as_str().unwrap_or_default().to_owned();
    Some(if request.get("connect").is_some() {
        viewer.role().await?;
        let client = format!("{}-{id}", viewer.account_id);
        let ping = HEARTBEAT.as_secs();
        json!({ "id": id, "connect": { "client": client, "version": env!("CARGO_PKG_VERSION"), "ping": ping, "pong": true } })
    } else if request.get("subscribe").is_some() {
        let channel = channel("subscribe");
        match internal(&channel) {
            Some(internal) if join(viewer, channels, &channel, internal.clone()).await? => {
                // The frame last pushed there, so a panel draws before the next push.
                let last = recent(viewer.org_id, &internal)
                    .pop()
                    .map(|(_, data)| data)
                    .filter(|data| data.get("schema").is_some())
                    .or_else(|| plugin::empty(&internal));
                let joined = last.map_or_else(|| json!({}), |data| json!({ "data": data }));
                json!({ "id": id, "subscribe": joined })
            }
            _ => denied,
        }
    } else if request.get("unsubscribe").is_some() {
        channels.remove(&channel("unsubscribe"));
        json!({ "id": id, "unsubscribe": {} })
    } else if request.get("publish").is_some() {
        // Notices between viewers, such as who is editing, are accepted and not passed on.
        match channels.contains_key(&channel("publish")) {
            true => json!({ "id": id, "publish": {} }),
            false => denied,
        }
    } else if request.get("presence").is_some() {
        json!({ "id": id, "presence": { "presence": {} } })
    } else {
        json!({ "id": id, "error": { "code": 108, "message": "not available" } })
    })
}

/// A dashboard change in the words of the frontend, other data as it is.
fn shaped(event: &Event) -> Value {
    let Some(uid) = event.channel.strip_prefix("dashboard/") else {
        return event.data.clone();
    };
    let action = match event.data["action"] == "delete" {
        true => "deleted",
        false => "saved",
    };
    json!({ "uid": uid, "action": action, "timestamp": chrono::Utc::now().timestamp_millis() })
}

#[derive(serde::Deserialize)]
struct Published {
    channel: String,
    data: Value,
}

/// The frontend's way to push: `channel` is `stream/<name>/...`.
async fn publish(
    me: Session,
    State(pool): State<PgPool>,
    Extension(hub): Extension<Hub>,
    Json(sent): Json<Published>,
) -> Result<Json<Value>, Error> {
    let name = sent
        .channel
        .strip_prefix("stream/")
        .and_then(|rest| rest.split('/').next());
    let name = name.ok_or(Error::new(StatusCode::BAD_REQUEST, "Only streams can be published to"))?;
    let body = Bytes::from(sent.data.to_string());
    let wide = Query(HashMap::new());
    let _ = push(me, State(pool), Extension(hub), Path(name.to_owned()), wide, body).await?;
    Ok(Json(json!({})))
}

/// The streams of the org that hold messages, with their rate over the last minute.
async fn listed(me: Session) -> Json<Value> {
    let since = chrono::Utc::now().timestamp_millis() - 60_000;
    let kept = RECENT.lock().unwrap_or_else(PoisonError::into_inner);
    let mut channels: Vec<(&String, &VecDeque<(i64, Value)>)> = kept
        .iter()
        .filter(|((org, channel), _)| *org == me.org_id && channel.starts_with("stream/"))
        .map(|((_, channel), list)| (channel, list))
        .collect();
    channels.sort_by_key(|(channel, _)| *channel);
    let channels: Vec<Value> = channels
        .into_iter()
        .map(|(channel, list)| {
            let rate = list.iter().filter(|(at, _)| *at >= since).count();
            let data = list
                .back()
                .map(|(_, data)| data)
                .filter(|data| data.get("schema").is_some());
            json!({ "channel": channel, "minute_rate": rate, "data": data })
        })
        .collect();
    Json(json!({ "channels": channels }))
}

/// The last messages of each channel, newest last, with when they arrived in milliseconds.
// ponytail: kept by this process alone, a shared store when several replicas must agree.
static RECENT: LazyLock<Mutex<Recent>> = LazyLock::new(Mutex::default);
type Recent = HashMap<(i64, String), VecDeque<(i64, Value)>>;
const KEPT_MESSAGES: usize = 500;
const KEPT_CHANNELS: usize = 200;

pub(crate) fn remember(org_id: i64, channel: &str, data: &Value) {
    let mut kept = RECENT.lock().unwrap_or_else(PoisonError::into_inner);
    let key = (org_id, channel.to_owned());
    if kept.len() >= KEPT_CHANNELS && !kept.contains_key(&key) {
        // Room is made by forgetting the channel that has been quiet longest.
        let quiet = kept.iter().min_by_key(|(_, list)| list.back().map(|m| m.0));
        if let Some(quiet) = quiet.map(|(key, _)| key.clone()) {
            kept.remove(&quiet);
        }
    }
    let list = kept.entry(key).or_default();
    if list.len() >= KEPT_MESSAGES {
        list.pop_front();
    }
    list.push_back((chrono::Utc::now().timestamp_millis(), data.clone()));
}

pub(crate) fn recent(org_id: i64, channel: &str) -> Vec<(i64, Value)> {
    let kept = RECENT.lock().unwrap_or_else(PoisonError::into_inner);
    let found = kept.get(&(org_id, channel.to_owned()));
    found.map(|list| list.iter().cloned().collect()).unwrap_or_default()
}

/// Publishes the body to `stream/<name>`: JSON as it is, anything else as text. Line protocol also
/// goes to `stream/<name>/<measurement>` as data frames, in the `gf_live_frame_format` asked for.
async fn push(
    me: Session,
    State(pool): State<PgPool>,
    Extension(hub): Extension<Hub>,
    Path(stream): Path<String>,
    Query(asked): Query<HashMap<String, String>>,
    body: Bytes,
) -> Result<Json<Value>, Error> {
    me.require_editor()?;
    if !valid_stream(&stream) {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "A stream name is 1 to 64 letters, digits, - or _",
        ));
    }
    if number(&pool, "live.max_connections", DEFAULT_CONNECTIONS).await? == 0 {
        return Err(Error::new(StatusCode::NOT_FOUND, "Live is switched off"));
    }
    if body.len() > number(&pool, "live.message_size_limit", DEFAULT_MESSAGE_BYTES).await? {
        return Err(Error::new(StatusCode::PAYLOAD_TOO_LARGE, "Message too large"));
    }
    hub.publish_body(me.org_id, &stream, wide_frames(&asked)?, &body);
    Ok(Json(json!({ "message": "Published" })))
}

fn wide_frames(asked: &HashMap<String, String>) -> Result<bool, Error> {
    match asked.get("gf_live_frame_format").map(String::as_str) {
        None | Some("" | "labels_column") => Ok(false),
        Some("wide") => Ok(true),
        Some(_) => Err(Error::new(StatusCode::BAD_REQUEST, "Unsupported frame format")),
    }
}

/// The same push over a socket, one body to a message, the way Telegraf's websocket output sends.
async fn push_socket(
    me: Session,
    State(pool): State<PgPool>,
    Extension(hub): Extension<Hub>,
    Path(stream): Path<String>,
    Query(asked): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Result<Response, Error> {
    me.require_editor()?;
    if !valid_stream(&stream) {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "A stream name is 1 to 64 letters, digits, - or _",
        ));
    }
    // Asked after the role, so that a plain request is told who may, not how.
    let upgrade = upgrade.map_err(|refused| Error::new(refused.status(), "A WebSocket is expected"))?;
    let wide = wide_frames(&asked)?;
    let (slot, bytes) = hub.admit(&pool).await?;
    let viewer = Viewer::new(pool, me, &headers);
    Ok(upgrade
        .max_message_size(bytes)
        .on_upgrade(move |mut socket| async move {
            let _slot = slot;
            while let Some(Ok(message)) = socket.recv().await {
                let body = match &message {
                    Message::Text(text) => text.as_bytes(),
                    Message::Binary(body) => body,
                    Message::Close(_) => break,
                    _ => continue,
                };
                // The right to write is asked again, a socket outlives a role or a token.
                let role = viewer.role().await;
                if !matches!(role.as_deref(), Some(role @ ("Editor" | "Admin")) if !viewer.lost(role, "live:push").await) {
                    break;
                }
                hub.publish_body(viewer.org_id, &stream, wide, body);
            }
        }))
}

/// Keeps a pushed message and hands it to the sockets of this server.
fn hand_out(events: &broadcast::Sender<Event>, event: Event) {
    remember(event.org_id, &event.channel, &event.data);
    // Nobody listening is not an error.
    let _ = events.send(event);
}

/// A message another server, or this one, put on the relay.
fn deliver(events: &broadcast::Sender<Event>, body: &[u8]) {
    let Ok(mut message) = serde_json::from_slice::<Value>(body) else {
        return;
    };
    let data = message["data"].take();
    let (Some(org_id), Some(channel)) = (message["org"].as_i64(), message["channel"].as_str()) else {
        return;
    };
    let channel = channel.to_owned();
    hand_out(events, Event { org_id, channel, data });
}

impl Hub {
    fn publish_body(&self, org_id: i64, stream: &str, wide: bool, body: &[u8]) {
        let data = serde_json::from_slice(body).unwrap_or_else(|_| Value::from(String::from_utf8_lossy(body)));
        let now = chrono::Utc::now().timestamp_millis();
        let frames = data.as_str().and_then(|text| lines::frames(text, now, wide));
        let whole = (format!("stream/{stream}"), data);
        let measured = frames.into_iter().flatten();
        let measured = measured.map(|(name, frame)| (format!("stream/{stream}/{name}"), frame));
        for (channel, data) in std::iter::once(whole).chain(measured) {
            // Every server, this one too, gets it back from the engine.
            if let Some(relay) = &self.relay {
                let message = json!({ "org": org_id, "channel": channel, "data": data });
                if relay.try_send(message.to_string()).is_err() {
                    tracing::warn!("a live message was dropped, the relay is behind");
                }
                continue;
            }
            hand_out(&self.events, Event { org_id, channel, data });
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_client_too_far_behind_is_given_up() {
        let (queue, _queued) = tokio::sync::mpsc::unbounded_channel();
        let outbox = super::Outbox {
            queue,
            waiting: Default::default(),
            limit: 10,
        };
        assert!(outbox.send(serde_json::json!("12345")));
        assert!(!outbox.send(serde_json::json!("12345")));
    }

    use super::*;
    use crate::{access::testing::*, platform, sso};
    use axum::body::Body;
    use tokio::net::TcpStream;
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite};
    use tower::ServiceExt as _;

    type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

    fn ticket(role: &str) -> String {
        let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs();
        let mut claims = sso::tests::claims(role, now + 60);
        claims["email"] = json!(format!("{role}@example.com"));
        sso::tests::sign(sso::tests::SECRET, &claims)
    }

    /// One application, served for sockets and also called directly so both share the hub.
    struct Server {
        app: Router,
        address: String,
    }

    impl Server {
        async fn start(pool: &PgPool) -> Self {
            let state = AppState {
                pool: pool.clone(),
                secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
            };
            let app = crate::app(state);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let served = app.clone();
            tokio::spawn(async move { axum::serve(listener, served).await });
            Self { app, address }
        }

        async fn open(&self, role: &str, origin: Option<&str>) -> Result<Socket, tungstenite::Error> {
            use tungstenite::client::IntoClientRequest as _;
            let mut request = format!("ws://{}/api/live/ws", self.address).into_client_request()?;
            request.headers_mut().insert(sso::HEADER, ticket(role).parse().unwrap());
            if let Some(origin) = origin {
                request.headers_mut().insert("origin", origin.parse().unwrap());
            }
            Ok(connect_async(request).await?.0)
        }

        async fn push(&self, role: &str, data: Value) -> u16 {
            let request = axum::http::Request::post("/api/live/push/cpu")
                .header(sso::HEADER, ticket(role))
                .body(Body::from(data.to_string()))
                .unwrap();
            self.app.clone().oneshot(request).await.unwrap().status().as_u16()
        }
    }

    async fn next(socket: &mut Socket) -> Option<Value> {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
                .await
                .expect("a message within ten seconds")?
                .ok()?;
            match message {
                tungstenite::Message::Text(text) => return serde_json::from_str(&text).ok(),
                tungstenite::Message::Close(_) => return None,
                _ => {}
            }
        }
    }

    async fn subscribe(socket: &mut Socket, channel: &str) -> Value {
        let request = json!({ "subscribe": channel }).to_string();
        socket.send(tungstenite::Message::text(request)).await.unwrap();
        next(socket).await.unwrap()
    }

    async fn save(pool: &PgPool, title: &str) {
        let body = json!({ "dashboard": { "uid": "d1", "title": title }, "overwrite": true });
        root(pool, "POST", "/api/dashboards/db", body).await;
    }

    #[sqlx::test]
    async fn dashboard_changes_reach_those_who_may_see_the_dashboard(pool: PgPool) {
        viewer(&pool).await;
        save(&pool, "One").await;
        let server = Server::start(&pool).await;
        let mut socket = server.open("user", None).await.unwrap();
        assert_eq!(subscribe(&mut socket, "dashboard/d1").await["subscribed"], true);
        assert_eq!(subscribe(&mut socket, "dashboard/none").await["error"], "Not found");
        save(&pool, "Two").await;
        let event = next(&mut socket).await.unwrap();
        assert_eq!(
            (&event["channel"], &event["data"]["action"], &event["data"]["version"]),
            (&json!("dashboard/d1"), &json!("update"), &json!(2))
        );

        // Narrowing the permissions silences an open subscription and refuses a new one.
        let only_admins = json!({ "items": [{ "role": "Admin", "permission": 4 }] });
        root(&pool, "POST", "/api/dashboards/uid/d1/permissions", only_admins).await;
        save(&pool, "Three").await;
        assert_eq!(subscribe(&mut socket, "dashboard/d1").await["error"], "Not found");

        other_org(&pool).await;
        let mut elsewhere = server.open("superadmin", None).await.unwrap();
        assert_eq!(subscribe(&mut elsewhere, "dashboard/d1").await["error"], "Not found");
    }

    #[sqlx::test]
    async fn pushed_metrics_stay_in_their_org_and_need_an_editor(pool: PgPool) {
        let id = viewer(&pool).await;
        let server = Server::start(&pool).await;
        let mut socket = server.open("user", None).await.unwrap();
        assert_eq!(subscribe(&mut socket, "stream/cpu").await["subscribed"], true);
        assert_eq!(server.push("user", json!({ "v": 0 })).await, 403);
        other_org(&pool).await;
        assert_eq!(server.push("superadmin", json!({ "v": 1 })).await, 200);
        root(&pool, "POST", "/api/user/using/1", Value::Null).await;
        assert_eq!(server.push("superadmin", json!({ "v": 2 })).await, 200);
        assert_eq!(next(&mut socket).await.unwrap()["data"]["v"], 2);

        // A removed member is disconnected at the next message.
        root(&pool, "DELETE", &format!("/api/org/users/{id}"), Value::Null).await;
        server.push("superadmin", json!({ "v": 3 })).await;
        assert_eq!(next(&mut socket).await, None);
    }

    #[sqlx::test]
    async fn the_dashboard_frontend_speaks_the_centrifugo_protocol(pool: PgPool) {
        viewer(&pool).await;
        save(&pool, "One").await;
        let server = Server::start(&pool).await;
        let mut socket = server.open("user", None).await.unwrap();
        let opening =
            "{\"id\":1,\"connect\":{}}\n{\"id\":2,\"subscribe\":{\"channel\":\"default/grafana/dashboard/uid/d1\"}}";
        socket.send(tungstenite::Message::text(opening)).await.unwrap();
        // The first beat of the server may come in between.
        async fn reply(socket: &mut Socket) -> Value {
            loop {
                let message = next(socket).await.unwrap();
                if message != json!({}) {
                    return message;
                }
            }
        }
        assert_eq!(reply(&mut socket).await["connect"]["pong"], true);
        assert_eq!(reply(&mut socket).await, json!({ "id": 2, "subscribe": {} }));
        let stream = json!({ "id": 3, "subscribe": { "channel": "default/stream/cpu/load" } });
        socket
            .send(tungstenite::Message::text(stream.to_string()))
            .await
            .unwrap();
        assert_eq!(reply(&mut socket).await["id"], 3);
        let other = json!({ "id": 4, "subscribe": { "channel": "default/grafana/dashboard/uid/none" } });
        socket
            .send(tungstenite::Message::text(other.to_string()))
            .await
            .unwrap();
        assert_eq!(reply(&mut socket).await["error"]["code"], 103);

        save(&pool, "Two").await;
        let push = reply(&mut socket).await["push"].clone();
        assert_eq!(push["channel"], "default/grafana/dashboard/uid/d1", "{push}");
        assert_eq!(
            (&push["pub"]["data"]["action"], &push["pub"]["data"]["uid"]),
            (&json!("saved"), &json!("d1"))
        );

        let sent = json!({ "channel": "stream/cpu/load", "data": { "schema": { "fields": [] } } });
        root(&pool, "POST", "/api/live/publish", sent).await;
        // Published through the same hub only when the served app is asked.
        assert_eq!(server.push("superadmin", json!({ "v": 7 })).await, 200);
        let push = reply(&mut socket).await["push"].clone();
        assert_eq!(
            (&push["channel"], &push["pub"]["data"]["v"]),
            (&json!("default/stream/cpu/load"), &json!(7))
        );
        let listed = root(&pool, "GET", "/api/live/list", Value::Null).await;
        let cpu = listed["channels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["channel"] == "stream/cpu");
        assert!(cpu.is_some_and(|c| c["minute_rate"].as_u64() >= Some(1)), "{listed}");
    }

    #[sqlx::test]
    async fn line_protocol_reaches_a_panel_as_frames(pool: PgPool) {
        viewer(&pool).await;
        let server = Server::start(&pool).await;
        let mut socket = server.open("user", None).await.unwrap();
        let subscribe = |id: u64, channel: &str| json!({ "id": id, "subscribe": { "channel": channel } }).to_string();
        let opening = format!(
            "{{\"id\":1,\"connect\":{{}}}}\n{}",
            subscribe(2, "default/stream/cpu/load")
        );
        socket.send(tungstenite::Message::text(opening)).await.unwrap();
        async fn reply(socket: &mut Socket) -> Value {
            loop {
                let message = next(socket).await.unwrap();
                if message != json!({}) {
                    return message;
                }
            }
        }
        reply(&mut socket).await;
        reply(&mut socket).await;
        let lines = json!("load,host=a one=0.5 1000000000\nother v=1");
        assert_eq!(server.push("superadmin", lines).await, 200);
        let data = reply(&mut socket).await["push"]["pub"]["data"].clone();
        assert_eq!(data["schema"]["name"], "load", "{data}");
        assert_eq!(data["data"]["values"], json!([["host=a"], [1000], [0.5]]));

        // A panel that comes later gets the last frame at once.
        let later = subscribe(3, "default/stream/cpu/other");
        socket.send(tungstenite::Message::text(later)).await.unwrap();
        let joined = reply(&mut socket).await;
        assert_eq!(joined["subscribe"]["data"]["schema"]["name"], "other", "{joined}");
    }

    #[sqlx::test]
    async fn a_data_source_stream_sends_readings(pool: PgPool) {
        viewer(&pool).await;
        let server = Server::start(&pool).await;
        let mut socket = server.open("user", None).await.unwrap();
        let opening = [
            json!({ "id": 1, "connect": {} }),
            json!({ "id": 2, "subscribe": { "channel": "default/plugin/testdata/random-20Hz-stream" } }),
        ]
        .map(|command| command.to_string())
        .join("\n");
        socket.send(tungstenite::Message::text(opening)).await.unwrap();
        loop {
            let message = next(&mut socket).await.unwrap();
            if let Some(values) = message["push"]["pub"]["data"]["data"]["values"].as_array() {
                assert_eq!(values.len(), 4, "{message}");
                break;
            }
        }
    }

    #[sqlx::test]
    async fn a_streaming_simulation_names_a_channel_that_sends_readings(pool: PgPool) {
        use crate::tests::call;

        // The next message that is not a heartbeat.
        async fn reply(socket: &mut Socket) -> Value {
            loop {
                let message = next(socket).await.unwrap();
                if message != json!({}) {
                    return message;
                }
            }
        }

        viewer(&pool).await;
        let source = json!({ "name": "Sample", "uid": "sample", "type": "testdata" });
        let (status, _) = call(&pool, "POST", "/api/datasources", Some("superadmin"), Some(source)).await;
        assert_eq!(status, 200);
        let to = chrono::Utc::now().timestamp_millis();
        let body = json!({ "from": (to - 1000).to_string(), "to": to.to_string(), "queries": [{
            "refId": "A", "datasource": { "uid": "sample" }, "scenarioId": "simulation",
            "sim": { "key": { "type": "sine", "tick": 20 }, "stream": true } }] });
        let (status, out) = call(&pool, "POST", "/api/ds/query", Some("user"), Some(body)).await;
        assert_eq!(status, 200, "{out}");
        let schema = &out["results"]["A"]["frames"][0]["schema"];
        assert_eq!(schema["meta"]["channel"], "ds/sample/sim/sine/20hz", "{out}");

        let server = Server::start(&pool).await;
        let mut socket = server.open("user", None).await.unwrap();
        let subscribe = |id: u64, channel: &str| {
            let command = json!({ "id": id, "subscribe": { "channel": channel } });
            tungstenite::Message::text(command.to_string())
        };
        let connect = tungstenite::Message::text(json!({ "id": 1, "connect": {} }).to_string());
        socket.send(connect).await.unwrap();
        reply(&mut socket).await;
        for (id, channel) in [
            (2, "default/ds/other/sim/sine/20hz"),
            (3, "default/ds/sample/sim/nope/20hz"),
        ] {
            socket.send(subscribe(id, channel)).await.unwrap();
            let denied = reply(&mut socket).await;
            assert_eq!(denied["error"]["code"], 103, "{denied}");
        }
        socket
            .send(subscribe(4, "default/ds/sample/sim/sine/20hz"))
            .await
            .unwrap();
        loop {
            let message = reply(&mut socket).await;
            let data = &message["push"]["pub"]["data"];
            if data["data"]["values"].is_array() {
                assert_eq!(data["schema"]["fields"][1]["name"], "value", "{message}");
                break;
            }
        }

        // Who may not query the source does not get its stream either.
        sqlx::query(
            "INSERT INTO resource_acl (org_id, kind, resource_id, builtin, permission)
             SELECT org_id, 'datasources', id, 'Admin', 4 FROM data_source WHERE uid = 'sample'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut socket = server.open("user", None).await.unwrap();
        let connect = tungstenite::Message::text(json!({ "id": 1, "connect": {} }).to_string());
        socket.send(connect).await.unwrap();
        reply(&mut socket).await;
        socket
            .send(subscribe(2, "default/ds/sample/sim/sine/20hz"))
            .await
            .unwrap();
        let denied = reply(&mut socket).await;
        assert_eq!(denied["error"]["code"], 103, "{denied}");
    }

    #[sqlx::test]
    async fn a_loki_tail_channel_sends_the_lines_of_its_query(pool: PgPool) {
        use crate::tests::call;

        let reply = || async {
            let now = chrono::Utc::now().timestamp_millis();
            Json(
                json!({ "status": "success", "data": { "resultType": "streams", "result": [
                { "stream": { "app": "web" }, "values": [[format!("{now}000000"), "hello"]] } ] } }),
            )
        };
        let loki = axum::Router::new().fallback(reply);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, loki).await.unwrap() });
        viewer(&pool).await;
        let source = json!({ "name": "L", "uid": "loki", "type": "loki", "url": url });
        let (status, _) = call(&pool, "POST", "/api/datasources", Some("superadmin"), Some(source)).await;
        assert_eq!(status, 200);

        let server = Server::start(&pool).await;
        let mut socket = server.open("user", None).await.unwrap();
        let connect = json!({ "id": 1, "connect": {} }).to_string();
        socket.send(tungstenite::Message::text(connect)).await.unwrap();
        let subscribe = json!({ "id": 2, "subscribe": { "channel": "default/ds/loki/tail/one",
            "data": { "refId": "A", "expr": "{app=\"web\"}" } } });
        socket
            .send(tungstenite::Message::text(subscribe.to_string()))
            .await
            .unwrap();
        loop {
            let message = next(&mut socket).await.unwrap();
            let data = &message["push"]["pub"]["data"];
            if data["data"]["values"].is_array() {
                assert_eq!(data["data"]["values"][2], json!(["hello"]), "{message}");
                break;
            }
        }
    }

    #[sqlx::test]
    async fn line_protocol_is_taken_over_a_socket_from_editors_only(pool: PgPool) {
        use tungstenite::client::IntoClientRequest as _;
        viewer(&pool).await;
        let server = Server::start(&pool).await;
        let push = |role: &str, origin: Option<&'static str>| {
            let url = format!("ws://{}/api/live/push/socket", server.address);
            let mut request = url.into_client_request().unwrap();
            request.headers_mut().insert(sso::HEADER, ticket(role).parse().unwrap());
            if let Some(origin) = origin {
                request.headers_mut().insert("origin", origin.parse().unwrap());
            }
            connect_async(request)
        };
        assert!(push("user", None).await.is_err());
        assert!(push("superadmin", Some("https://elsewhere.example")).await.is_err());
        let mut socket = push("superadmin", None).await.unwrap().0;
        let line = tungstenite::Message::text("load one=0.5 1000000000");
        socket.send(line).await.unwrap();
        let mut frames = Vec::new();
        for _ in 0..100 {
            frames = recent(1, "stream/socket/load");
            if !frames.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(frames[0].1["data"]["values"], json!([[""], [1000], [0.5]]));
    }

    #[sqlx::test]
    async fn no_socket_is_opened_once_live_is_switched_off(pool: PgPool) {
        let settings = platform::read(|name| (name == "ZENITH_LIVE_MAX_CONNECTIONS").then(|| "0".into())).unwrap();
        platform::store(&pool, &settings).await.unwrap();
        let server = Server::start(&pool).await;
        assert!(server.open("user", None).await.is_err());
    }

    #[sqlx::test]
    async fn another_origin_and_too_many_sockets_are_refused(pool: PgPool) {
        let settings = platform::read(|name| (name == "ZENITH_LIVE_MAX_CONNECTIONS").then(|| "1".into())).unwrap();
        platform::store(&pool, &settings).await.unwrap();
        let server = Server::start(&pool).await;
        assert!(server.open("user", Some("https://elsewhere.example")).await.is_err());
        let first = server.open("user", None).await.unwrap();
        assert!(server.open("user", None).await.is_err());
        drop(first);
    }
}
