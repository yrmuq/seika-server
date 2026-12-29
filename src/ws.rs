use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use uuid::Uuid;

const EVENTS: &str = "seika:ws:events";
const PRESENCE: &str = "seika:ws:presence";
const HEARTBEAT: Duration = Duration::from_secs(10);
const LEASE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BusEnvelope {
    #[serde(default)]
    origin: Uuid,
    targets: Vec<Uuid>,
    event: WsEvent,
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    origin: Uuid,
    users: HashSet<Uuid>,
    request_peers: bool,
}

#[derive(Default)]
struct Cluster {
    peers: HashMap<Uuid, (Instant, HashSet<Uuid>)>,
    changed: HashSet<Uuid>,
    resync: HashSet<Uuid>,
    dirty: bool,
    request_peers: bool,
}

impl Cluster {
    fn online(&self, user: Uuid) -> bool {
        self.peers.values().any(|(_, users)| users.contains(&user))
    }

    fn observe(&mut self, snapshot: Snapshot, now: Instant) {
        self.dirty |= snapshot.request_peers;
        let old = self
            .peers
            .remove(&snapshot.origin)
            .map(|(_, ids)| ids)
            .unwrap_or_default();
        for &user in old.symmetric_difference(&snapshot.users) {
            if !self.online(user) {
                self.changed.insert(user);
            }
        }
        if !snapshot.users.is_empty() {
            self.peers
                .insert(snapshot.origin, (now + LEASE, snapshot.users));
        }
    }

    fn expire(&mut self, now: Instant) {
        let stale: Vec<_> = self
            .peers
            .iter()
            .filter_map(|(&id, (until, _))| (*until <= now).then_some(id))
            .collect();
        for origin in stale {
            self.observe(
                Snapshot {
                    origin,
                    users: HashSet::new(),
                    request_peers: false,
                },
                now,
            );
        }
    }
}

type LocalSockets = DashMap<Uuid, Vec<(Uuid, mpsc::Sender<String>)>>;

#[derive(Clone, Default)]
pub struct WsHub {
    origin: Uuid,
    connections: Arc<LocalSockets>,
    redis_client: Option<redis::Client>,
    cluster: Arc<Mutex<Cluster>>,
}

impl WsHub {
    pub fn new(redis_url: Option<&str>, db: sqlx::PgPool) -> Self {
        let redis_client = redis_url.and_then(|u| redis::Client::open(u).ok());
        let hub = Self {
            origin: Uuid::now_v7(),
            redis_client,
            ..Self::default()
        };
        if let Some(client) = hub.redis_client.clone() {
            let subscriber = hub.clone();
            let publisher = hub.clone();
            tokio::spawn(async move {
                tokio::join!(
                    subscriber.run_redis_subscriber(&client),
                    publisher.run_cluster(&client, &db)
                );
            });
        }
        hub
    }

    pub fn register(&self, user_id: Uuid) -> (Uuid, mpsc::Receiver<String>) {
        let conn_id = Uuid::now_v7();
        let (tx, rx) = mpsc::channel(128);
        self.connections
            .entry(user_id)
            .or_default()
            .push((conn_id, tx));
        self.mark_dirty();
        (conn_id, rx)
    }

    pub fn unregister(&self, user_id: Uuid, conn_id: Uuid) {
        if self
            .connections
            .remove_if_mut(&user_id, |_, list| {
                list.retain(|(id, _)| *id != conn_id);
                list.is_empty()
            })
            .is_some()
        {
            self.mark_dirty();
        }
    }

    pub fn disconnect(&self, user: Uuid) {
        if self.connections.remove(&user).is_some() {
            self.mark_dirty();
        }
    }

    fn mark_dirty(&self) {
        if self.redis_client.is_some() {
            self.cluster.lock().unwrap().dirty = true;
        }
    }

    pub fn is_online(&self, user_id: Uuid) -> bool {
        self.connections.contains_key(&user_id)
            || (self.redis_client.is_some() && self.cluster.lock().unwrap().online(user_id))
    }

    pub async fn broadcast_to(
        &self,
        targets: &[Uuid],
        event_type: &str,
        payload: serde_json::Value,
    ) {
        if targets.is_empty() {
            return;
        }
        let event = WsEvent {
            event_type: event_type.to_string(),
            payload,
        };
        self.deliver_local(targets, &event);
        if let Some(client) = &self.redis_client {
            let envelope = BusEnvelope {
                origin: self.origin,
                targets: targets.to_vec(),
                event,
            };
            if !publish(client, EVENTS, &envelope).await {
                self.queue_refresh(targets);
                tracing::warn!(code = "SEIKA-SRV-9004", "Remote event delivery unavailable");
            }
        }
    }

    // Only replay an empty invalidation. An old event could contain deleted or inaccessible data.
    fn queue_refresh(&self, targets: &[Uuid]) {
        self.cluster
            .lock()
            .unwrap()
            .resync
            .extend(targets.iter().copied());
    }

    pub(crate) fn refresh_local(&self, targets: &[Uuid]) {
        self.deliver_local(targets, &refresh_event());
    }

    pub(crate) fn deliver_local(&self, targets: &[Uuid], event: &WsEvent) {
        let Ok(raw) = serde_json::to_string(event) else {
            return;
        };
        for user_id in targets {
            if self
                .connections
                .remove_if_mut(user_id, |_, list| {
                    list.retain(|(_, tx)| tx.try_send(raw.clone()).is_ok());
                    list.is_empty()
                })
                .is_some()
            {
                self.mark_dirty();
            }
        }
    }

    async fn run_cluster(&self, client: &redis::Client, db: &sqlx::PgPool) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut next = Instant::now();
        loop {
            tick.tick().await;
            let now = Instant::now();
            let (send, request_peers, targets, changed) = {
                let mut cluster = self.cluster.lock().unwrap();
                cluster.expire(now);
                (
                    std::mem::take(&mut cluster.dirty) || now >= next,
                    std::mem::take(&mut cluster.request_peers),
                    cluster.resync.drain().collect::<Vec<_>>(),
                    cluster.changed.drain().collect::<Vec<_>>(),
                )
            };
            if send {
                let snapshot = Snapshot {
                    origin: self.origin,
                    users: self.connections.iter().map(|e| *e.key()).collect(),
                    request_peers,
                };
                if publish(client, PRESENCE, &snapshot).await {
                    next = now + HEARTBEAT;
                } else {
                    let mut cluster = self.cluster.lock().unwrap();
                    cluster.dirty = true;
                    cluster.request_peers |= request_peers;
                }
            }
            if !targets.is_empty() {
                let retry = BusEnvelope {
                    origin: self.origin,
                    targets,
                    event: refresh_event(),
                };
                if !publish(client, EVENTS, &retry).await {
                    self.queue_refresh(&retry.targets);
                }
            }
            let changed: Vec<_> = changed
                .into_iter()
                .filter(|id| !self.connections.contains_key(id))
                .collect();
            if changed.is_empty() || self.connections.is_empty() {
                continue;
            }
            // A busy database must not delay publication beyond the presence lease.
            let update = crate::routes::users::notify_presence(db, self, &changed, true);
            if !matches!(
                tokio::time::timeout(Duration::from_secs(3), update).await,
                Ok(Ok(()))
            ) {
                self.cluster.lock().unwrap().changed.extend(changed);
            }
        }
    }

    async fn run_redis_subscriber(&self, client: &redis::Client) {
        use futures_util::StreamExt;
        loop {
            let subscribe = async {
                let mut pubsub = client.get_async_pubsub().await?;
                pubsub.subscribe(EVENTS).await?;
                pubsub.subscribe(PRESENCE).await?;
                Ok::<_, redis::RedisError>(pubsub)
            };
            if let Ok(Ok(mut pubsub)) =
                tokio::time::timeout(Duration::from_secs(5), subscribe).await
            {
                {
                    let mut cluster = self.cluster.lock().unwrap();
                    cluster.dirty = true;
                    cluster.request_peers = true;
                }
                let targets: Vec<_> = self.connections.iter().map(|e| *e.key()).collect();
                self.refresh_local(&targets);
                let mut stream = pubsub.on_message();
                while let Ok(Some(msg)) = tokio::time::timeout(LEASE, stream.next()).await {
                    let Ok(payload) = msg.get_payload::<String>() else {
                        continue;
                    };
                    match msg.get_channel_name() {
                        PRESENCE => {
                            if let Ok(snapshot) = serde_json::from_str::<Snapshot>(&payload)
                                && snapshot.origin != self.origin
                            {
                                self.cluster
                                    .lock()
                                    .unwrap()
                                    .observe(snapshot, Instant::now());
                            }
                        }
                        EVENTS => {
                            if let Ok(env) = serde_json::from_str::<BusEnvelope>(&payload)
                                && env.origin != self.origin
                            {
                                self.deliver_local(&env.targets, &env.event);
                            }
                        }
                        _ => {}
                    }
                }
            }
            tracing::warn!(
                code = "SEIKA-SRV-9005",
                "Redis subscription unavailable, retrying"
            );
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }
}

fn refresh_event() -> WsEvent {
    WsEvent {
        event_type: "sync.required".into(),
        payload: serde_json::json!({}),
    }
}

async fn publish(client: &redis::Client, channel: &str, value: &impl Serialize) -> bool {
    let Ok(raw) = serde_json::to_string(value) else {
        return false;
    };
    let send = async {
        let mut conn = client.get_multiplexed_async_connection().await?;
        redis::cmd("PUBLISH")
            .arg(channel)
            .arg(raw)
            .query_async::<i64>(&mut conn)
            .await
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(2), send).await,
        Ok(Ok(1..))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn slow_reader_does_not_block_another_connection() {
        let hub = WsHub::default();
        let id = Uuid::now_v7();
        let (old, mut slow) = hub.register(id);
        let (_, mut live) = hub.register(id);
        for n in 0..129 {
            hub.broadcast_to(&[id], "test", serde_json::json!(n)).await;
            assert!(live.try_recv().is_ok());
        }
        assert!(slow.is_closed());
        assert_eq!(slow.len(), 128);
        slow.close();
        hub.unregister(id, old);
        assert!(hub.is_online(id));
        hub.disconnect(id);
        assert!(live.recv().await.is_none());
    }

    #[test]
    fn only_last_instance_expiring_changes_presence() {
        let mut cluster = Cluster::default();
        let a = Uuid::now_v7();
        let b = Uuid::now_v7();
        let user = Uuid::now_v7();
        let now = Instant::now();
        let frame = |origin, online| Snapshot {
            origin,
            users: if online {
                HashSet::from([user])
            } else {
                HashSet::new()
            },
            request_peers: false,
        };
        cluster.observe(frame(a, true), now);
        assert!(cluster.changed.remove(&user));
        cluster.observe(frame(b, true), now + HEARTBEAT);
        cluster.observe(frame(a, false), now + HEARTBEAT);
        cluster.expire(now + LEASE);
        assert!(cluster.online(user));
        assert!(cluster.changed.is_empty());
        cluster.expire(now + HEARTBEAT + LEASE);
        assert!(!cluster.online(user));
        assert!(cluster.changed.contains(&user));
    }

    #[test]
    fn failed_events_coalesce_into_one_targeted_empty_refresh() {
        let hub = WsHub::default();
        let user = Uuid::now_v7();
        let (_, mut receiver) = hub.register(user);
        let (_, mut other) = hub.register(Uuid::now_v7());
        hub.queue_refresh(&[user]);
        hub.queue_refresh(&[user]);
        let targets: Vec<_> = hub.cluster.lock().unwrap().resync.drain().collect();
        hub.refresh_local(&targets);
        let event: WsEvent = serde_json::from_str(&receiver.try_recv().unwrap()).unwrap();
        assert_eq!(event.event_type, "sync.required");
        assert_eq!(event.payload, serde_json::json!({}));
        assert!(receiver.try_recv().is_err());
        assert!(other.try_recv().is_err());
    }
}
