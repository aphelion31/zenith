//! Carries pushed live messages between servers over Redis or NATS (`live.ha_engine`). Both are
//! spoken as their plain text protocols over TCP: no TLS, no cluster.
//! Dependencies: tokio. Main functions: configure, start. Side effects: connects to the engine.

use std::{io, sync::OnceLock, time::Duration};

use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::{TcpStream, tcp::OwnedReadHalf},
    sync::mpsc,
};

use crate::platform::{self, Settings};

/// Messages that may wait while the engine is slow or away.
const WAITING: usize = 1024;
/// The largest message taken from the engine.
const LARGEST: usize = 16 << 20;

#[derive(Clone)]
pub struct Config {
    nats: bool,
    address: String,
    password: Option<String>,
    /// The Redis channel or NATS subject all servers of one installation share.
    topic: String,
}

static CONFIG: OnceLock<Config> = OnceLock::new();

/// Takes the engine from the settings, before the router is built. The password is a secret, so
/// it is read from the environment alone and never stored with the settings.
pub fn configure(settings: &Settings, password: Option<String>) {
    let get = |key| platform::value(settings, key);
    let Some(engine) = get("live.ha_engine") else { return };
    let nats = engine == "nats";
    let standard = if nats { "127.0.0.1:4222" } else { "127.0.0.1:6379" };
    let _ = CONFIG.set(Config {
        nats,
        address: get("live.ha_engine_address").unwrap_or(standard).to_owned(),
        password: password.filter(|password| !password.is_empty()),
        topic: format!("{}zenith.live", get("live.ha_prefix").unwrap_or_default()),
    });
}

pub(super) fn configured() -> Option<Config> {
    CONFIG.get().cloned()
}

/// Sends what is put in the returned queue to the engine, and hands `deliver` every message of
/// the installation, this server's own included. Reconnects for as long as the queue is open.
pub(super) fn start(config: Config, deliver: impl Fn(&[u8]) + Send + Sync + 'static) -> mpsc::Sender<String> {
    let (send, mut outgoing) = mpsc::channel(WAITING);
    tokio::spawn(async move {
        loop {
            let ended = match config.nats {
                true => nats(&config, &mut outgoing, &deliver).await,
                false => redis(&config, &mut outgoing, &deliver).await,
            };
            let Err(error) = ended else { return };
            tracing::warn!(%error, "the live relay is not connected");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
    send
}

fn broken(why: impl Into<String>) -> io::Error {
    io::Error::other(why.into())
}

/// One line without its ending.
async fn line(read: &mut BufReader<OwnedReadHalf>) -> io::Result<String> {
    let mut line = String::new();
    if read.take(64 << 10).read_line(&mut line).await? == 0 {
        return Err(broken("the engine closed the connection"));
    }
    Ok(line.trim_end().to_owned())
}

/// `length` bytes and the line ending after them.
async fn block(read: &mut BufReader<OwnedReadHalf>, length: &str) -> io::Result<Vec<u8>> {
    let length: usize = length.parse().map_err(|_| broken("not a length"))?;
    if length > LARGEST {
        return Err(broken("a message is too large"));
    }
    let mut block = vec![0; length + 2];
    read.read_exact(&mut block).await?;
    block.truncate(length);
    Ok(block)
}

/// A NATS connection both subscribes and publishes, and has to answer pings.
async fn nats(config: &Config, outgoing: &mut mpsc::Receiver<String>, deliver: &impl Fn(&[u8])) -> io::Result<()> {
    let (read, mut write) = TcpStream::connect(&config.address).await?.into_split();
    let mut read = BufReader::new(read);
    let mut hello = serde_json::json!({ "verbose": false, "pedantic": false, "name": "zenith" });
    if let Some(password) = &config.password {
        hello["auth_token"] = password.as_str().into();
    }
    let topic = &config.topic;
    let opening = format!("CONNECT {hello}\r\nSUB {topic} 1\r\n");
    write.write_all(opening.as_bytes()).await?;
    let (ping, mut pings) = mpsc::channel(4);
    let reading = async {
        loop {
            let line = line(&mut read).await?;
            if line.starts_with("MSG ") {
                let length = line.rsplit(' ').next().unwrap_or_default();
                deliver(&block(&mut read, length).await?);
            } else if line == "PING" {
                let _ = ping.send(()).await;
            } else if line.starts_with("-ERR") {
                return Err(broken(line));
            }
        }
    };
    let writing = async {
        loop {
            tokio::select! {
                message = outgoing.recv() => {
                    let Some(message) = message else { return Ok(()) };
                    let framed = format!("PUB {topic} {}\r\n{message}\r\n", message.len());
                    write.write_all(framed.as_bytes()).await?;
                }
                Some(()) = pings.recv() => write.write_all(b"PONG\r\n").await?,
            }
        }
    };
    tokio::select! {
        ended = reading => ended,
        ended = writing => ended,
    }
}

/// A Redis command as the array of bulk strings the server reads.
fn command(parts: &[&str]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", parts.len());
    for part in parts {
        out += &format!("${}\r\n{part}\r\n", part.len());
    }
    out.into_bytes()
}

/// One value of a reply that is not an array.
async fn value(read: &mut BufReader<OwnedReadHalf>) -> io::Result<Vec<u8>> {
    let line = line(read).await?;
    match line.split_at_checked(1) {
        Some(("$", length)) => block(read, length).await,
        Some(("+" | ":", value)) => Ok(value.as_bytes().to_vec()),
        Some(("-", error)) => Err(broken(error)),
        _ => Err(broken("not a Redis reply")),
    }
}

/// Connects and, with a password, signs in.
async fn open(config: &Config) -> io::Result<(BufReader<OwnedReadHalf>, tokio::net::tcp::OwnedWriteHalf)> {
    let (read, mut write) = TcpStream::connect(&config.address).await?.into_split();
    let mut read = BufReader::new(read);
    if let Some(password) = &config.password {
        write.write_all(&command(&["AUTH", password])).await?;
        value(&mut read).await?;
    }
    Ok((read, write))
}

/// A subscribed Redis connection cannot publish, so there are two.
async fn redis(config: &Config, outgoing: &mut mpsc::Receiver<String>, deliver: &impl Fn(&[u8])) -> io::Result<()> {
    let (mut heard, mut subscribe) = open(config).await?;
    let (mut answers, mut publish) = open(config).await?;
    subscribe.write_all(&command(&["SUBSCRIBE", &config.topic])).await?;
    let reading = async {
        loop {
            let head = line(&mut heard).await?;
            if !head.starts_with('*') {
                return Err(broken(head));
            }
            // Both `message` and the answer to SUBSCRIBE have three values.
            let kind = value(&mut heard).await?;
            value(&mut heard).await?;
            let body = value(&mut heard).await?;
            if kind == b"message" {
                deliver(&body);
            }
        }
    };
    let writing = async {
        while let Some(message) = outgoing.recv().await {
            publish
                .write_all(&command(&["PUBLISH", &config.topic, &message]))
                .await?;
            value(&mut answers).await?;
        }
        Ok(())
    };
    tokio::select! {
        ended = reading => ended,
        ended = writing => ended,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two servers of one installation: what either sends, both get. Runs where the variable
    /// names a server, as CI does.
    async fn both_get(nats: bool, variable: &str) {
        let Ok(address) = std::env::var(variable) else {
            eprintln!("{variable} is not set, nothing was checked");
            return;
        };
        let config = Config {
            nats,
            address,
            password: Some("zenith".into()),
            topic: format!("test-{}-zenith.live", std::process::id()),
        };
        let server = || {
            let (got, gotten) = mpsc::unbounded_channel();
            let send = start(config.clone(), move |body| {
                let _ = got.send(String::from_utf8_lossy(body).into_owned());
            });
            (send, gotten)
        };
        let (first, mut at_first) = server();
        let (_second, mut at_second) = server();
        let message = "{\"text\":\"two\\r\\nlines, é\"}";
        // Until both subscriptions stand.
        for _ in 0..100 {
            first.send(message.into()).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            if !at_first.is_empty() && !at_second.is_empty() {
                break;
            }
        }
        assert_eq!(at_first.try_recv().unwrap(), message);
        assert_eq!(at_second.try_recv().unwrap(), message);
    }

    #[tokio::test]
    async fn redis_carries_messages_between_servers() {
        both_get(false, "ZENITH_TEST_REDIS").await;
    }

    #[tokio::test]
    async fn nats_carries_messages_between_servers() {
        both_get(true, "ZENITH_TEST_NATS").await;
    }
}
