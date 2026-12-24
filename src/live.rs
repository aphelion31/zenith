//! Live updates over one WebSocket: dashboard changes and pushed metrics.
//!
//! The client sends `{"subscribe": channel}` or `{"unsubscribe": channel}`. Channels are
//! `dashboard/<uid>` and `stream/<name>`, always of the org the socket was opened in.

use std::{
    collections::{HashMap, HashSet, VecDeque},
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
        Path, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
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
}

pub fn router() -> Router<AppState> {
    let hub = Hub {
        events: broadcast::channel(256).0,
        listening: Arc::default(),
        open: Arc::default(),
    };
    Router::new()
        .route("/api/live/ws", get(connect))
        .route("/api/live/push/{stream}", post(push))
        .layer(Extension(hub))
}

impl Hub {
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

    /// Whether the channel may be read now. A dashboard follows its folder permissions.
    async fn may_read(&self, role: &str, channel: &str, deleted: bool) -> bool {
        match channel.split_once('/') {
            Some(("stream", name)) => valid_stream(name),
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
    let limit = number(&pool, "live.max_connections", DEFAULT_CONNECTIONS).await?;
    if limit == 0 {
        return Err(Error::new(StatusCode::NOT_FOUND, "Live is switched off"));
    }
    let slot = Slot(hub.open.clone());
    if hub.open.fetch_add(1, Ordering::SeqCst) >= limit {
        return Err(Error::new(StatusCode::TOO_MANY_REQUESTS, "Too many live connections"));
    }
    let bytes = number(&pool, "live.message_size_limit", DEFAULT_MESSAGE_BYTES).await?;
    hub.listen(&pool).await?;
    // The session already accepted the token, this only remembers which one it was.
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok()?.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| session::token_hash(token.trim()));
    let viewer = Viewer {
        pool,
        org_id: me.org_id,
        account_id: me.account_id,
        is_admin: me.is_admin,
        token,
    };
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
    let mut channels = HashSet::new();
    let mut beat = tokio::time::interval(HEARTBEAT);
    loop {
        tokio::select! {
            message = socket.next() => {
                let text = match message {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                    Some(Ok(_)) => continue,
                };
                let request: Value = serde_json::from_str(&text).unwrap_or_default();
                if let Some(channel) = request["unsubscribe"].as_str() {
                    channels.remove(channel);
                    continue;
                }
                let Some(channel) = request["subscribe"].as_str() else { continue };
                let Some(role) = viewer.role().await else { return };
                let reply = if channels.len() < MAX_CHANNELS && viewer.may_read(&role, channel, false).await {
                    channels.insert(channel.to_owned());
                    json!({ "channel": channel, "subscribed": true })
                } else {
                    json!({ "channel": channel, "error": "Not found" })
                };
                if !outbox.send(reply) {
                    return;
                }
            }
            event = events.recv() => {
                let event = match event {
                    Ok(event) => event,
                    // A slow reader misses messages, it does not lose the socket.
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return,
                };
                if event.org_id != viewer.org_id || !channels.contains(&event.channel) {
                    continue;
                }
                let Some(role) = viewer.role().await else { return };
                let deleted = event.data["action"] == "delete";
                if viewer.may_read(&role, &event.channel, deleted).await
                    && !outbox.send(json!({ "channel": event.channel, "data": event.data }))
                {
                    return;
                }
            }
            _ = beat.tick() => {
                if viewer.role().await.is_none() || !outbox.put(Message::Ping(Bytes::new())) {
                    return;
                }
            }
        }
    }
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

/// Publishes the body to `stream/<name>`: JSON as it is, anything else (line protocol) as text.
async fn push(
    me: Session,
    State(pool): State<PgPool>,
    Extension(hub): Extension<Hub>,
    Path(stream): Path<String>,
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
    let data = serde_json::from_slice(&body).unwrap_or_else(|_| String::from_utf8_lossy(&body).into());
    remember(me.org_id, &format!("stream/{stream}"), &data);
    // Nobody listening is not an error.
    let _ = hub.events.send(Event {
        org_id: me.org_id,
        channel: format!("stream/{stream}"),
        data,
    });
    Ok(Json(json!({ "message": "Published" })))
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
