//! `unified_alerting.ha_single_node_evaluation`: one server of those on a database evaluates the
//! rules and sends their notifications. It is the one that holds a PostgreSQL session advisory lock.

use std::time::Duration;

use sqlx::{Connection as _, PgConnection, PgPool};
use tokio::sync::{Mutex, OnceCell};

use super::{evaluator::lasting, settings::Settings};

/// The class and id of the lock of the leader.
const LOCK: (i32, i32) = (902, 1);
/// A leader whose database does not answer in this time no longer counts on its lock. Shorter than
/// the keepalives that make the database give the lock to another server.
const ANSWER: Duration = Duration::from_secs(5);

/// The standing of this process. With the mode off, every server leads.
#[derive(Default)]
pub struct Leader {
    /// The setting, read once.
    single: OnceCell<bool>,
    seat: Mutex<Seat>,
}

#[derive(Default)]
struct Seat {
    /// Kept while following too, so every try does not open a new one.
    connection: Option<PgConnection>,
    leads: bool,
    /// How often this process got the lock.
    term: u64,
}

impl Leader {
    /// The term this process leads in, taking the lock when it is free. None when another server
    /// has it or the database does not answer. Work started in one term must not go on in another:
    /// another server may have led in between.
    pub async fn term(&self, pool: &PgPool) -> Option<u64> {
        let single = self.single.get_or_try_init(|| async {
            let settings = Settings::load(pool).await?;
            Ok::<_, sqlx::Error>(settings.is("unified_alerting.ha_single_node_evaluation", "true"))
        });
        match single.await {
            Ok(false) => return Some(0),
            Ok(true) => {}
            Err(error) => {
                tracing::warn!(%error, "the settings were not read, alert rules wait");
                return None;
            }
        }
        let mut seat = self.seat.lock().await;
        if seat.leads {
            let ping = async {
                match &mut seat.connection {
                    Some(connection) => connection.ping().await.is_ok(),
                    None => false,
                }
            };
            if tokio::time::timeout(ANSWER, ping).await.unwrap_or(false) {
                return Some(seat.term);
            }
            tracing::warn!("this server no longer leads alert evaluation");
            (seat.connection, seat.leads) = (None, false);
        }
        match tokio::time::timeout(ANSWER, take(pool, seat.connection.take())).await {
            Ok(Ok((connection, taken))) => {
                seat.connection = Some(connection);
                if taken {
                    (seat.leads, seat.term) = (true, seat.term + 1);
                    tracing::info!("this server leads alert evaluation");
                }
            }
            Ok(Err(error)) => tracing::warn!(%error, "the lock of alert evaluation was not asked for"),
            Err(_) => tracing::warn!("the database did not answer about the lock of alert evaluation"),
        }
        seat.leads.then_some(seat.term)
    }

    /// Closes the connection that holds the lock, as when the process is killed.
    #[cfg(test)]
    pub(super) async fn disconnect(&self) {
        let connection = self.seat.lock().await.connection.take();
        connection.unwrap().close().await.unwrap();
    }
}

async fn take(pool: &PgPool, connection: Option<PgConnection>) -> Result<(PgConnection, bool), sqlx::Error> {
    let mut connection = match connection {
        Some(connection) => connection,
        None => lasting(pool).await?,
    };
    let taken = sqlx::query_scalar("SELECT pg_try_advisory_lock($1, $2)")
        .bind(LOCK.0)
        .bind(LOCK.1)
        .fetch_one(&mut connection)
        .await?;
    Ok((connection, taken))
}
