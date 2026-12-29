use std::collections::{HashMap, HashSet, VecDeque};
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
const BOT_NOTICE_LIMIT: usize = 4096;
const BOT_NOTICE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

// Keep only delivery hints. History still authorizes each message and bot in PostgreSQL.
#[derive(Clone, Serialize)]
pub(crate) struct BotNotice {
    #[serde(skip)]
    bot: Uuid,
    priority: String,
    collapse: Option<String>,
    bypass_mute: bool,
}

#[derive(Default)]
struct BotNotices {
    by_id: HashMap<Uuid, BotNotice>,
    expiry: VecDeque<(Instant, Uuid)>,
}

impl BotNotices {
    fn prune(&mut self, now: Instant) {
        while let Some(&(until, id)) = self.expiry.front() {
            if until > now && self.expiry.len() <= BOT_NOTICE_LIMIT {
                break;
            }
            self.expiry.pop_front();
            self.by_id.remove(&id);
        }
    }

    fn remember(&mut self, post: &serde_json::Value, now: Instant) {
        let uuid = |key: &str| post[key].as_str().and_then(|s| s.parse::<Uuid>().ok());
        let (Some(id), Some(bot)) = (uuid("id"), uuid("sender_bot_id")) else {
            return;
        };
        let Some(priority @ ("silent" | "normal" | "high" | "critical")) =
            post["priority"].as_str()
        else {
            return;
        };
        if self.by_id.contains_key(&id) {
            return;
        }
        let notice = BotNotice {
            bot,
            priority: priority.to_owned(),
            collapse: post["collapse"]
                .as_str()
                .map(|s| s.chars().take(64).collect()),
            bypass_mute: priority == "critical" && post["bypass_mute"].as_bool() == Some(true),
        };
        self.by_id.insert(id, notice);
        self.expiry.push_back((now + BOT_NOTICE_TTL, id));
        self.prune(now);
    }
}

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
    bot_notices: Arc<Mutex<BotNotices>>,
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

    pub(crate) fn remember_bot_post(&self, post: &serde_json::Value) {
        self.bot_notices
            .lock()
            .unwrap()
            .remember(post, Instant::now());
    }

    pub(crate) fn bot_notice(&self, id: Uuid, bot: Uuid, critical_push: bool) -> Option<BotNotice> {
        let mut notices = self.bot_notices.lock().unwrap();
        notices.prune(Instant::now());
        let mut notice = notices.by_id.get(&id).filter(|n| n.bot == bot)?.clone();
        notice.bypass_mute &= critical_push;
        Some(notice)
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
                                if env.event.event_type == "message.created"
                                    && env.event.payload["sender_bot_id"].is_string()
                                {
                                    self.remember_bot_post(&env.event.payload);
                                }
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

    #[test]
    fn recovered_bot_notices_require_original_and_current_permission() {
        let hub = WsHub::default();
        let (id, bot) = (Uuid::now_v7(), Uuid::now_v7());
        let mut post = serde_json::json!({"id": id, "sender_bot_id": bot});
        hub.remember_bot_post(&post);
        assert!(hub.bot_notice(id, bot, true).is_none());
        post["priority"] = "critical".into();
        post["bypass_mute"] = true.into();
        post["collapse"] = "weather".into();
        hub.remember_bot_post(&post);
        assert!(hub.bot_notice(id, Uuid::now_v7(), true).is_none());
        assert!(!hub.bot_notice(id, bot, false).unwrap().bypass_mute);
        assert!(hub.bot_notice(id, bot, true).unwrap().bypass_mute);

        for (priority, allowed) in [("critical", false), ("high", true), ("silent", false)] {
            let id = Uuid::now_v7();
            post["id"] = id.to_string().into();
            post["priority"] = priority.into();
            post["bypass_mute"] = allowed.into();
            hub.remember_bot_post(&post);
            let data = serde_json::json!(hub.bot_notice(id, bot, true).unwrap());
            assert_eq!(
                data,
                serde_json::json!({
                    "priority": priority, "collapse": "weather", "bypass_mute": false
                })
            );
        }
    }

    #[test]
    fn duplicate_bot_events_do_not_extend_expiry_or_consume_extra_slots() {
        let mut cache = BotNotices::default();
        let now = Instant::now();
        let first = Uuid::now_v7();
        let mut post = serde_json::json!({
            "id": first, "sender_bot_id": Uuid::now_v7(), "priority": "normal"
        });
        cache.remember(&post, now);
        cache.remember(&post, now + HEARTBEAT);
        assert_eq!(cache.expiry.len(), 1);
        cache.prune(now + BOT_NOTICE_TTL);
        assert!(cache.by_id.is_empty());
        cache.remember(&post, now);
        for _ in 0..BOT_NOTICE_LIMIT {
            post["id"] = Uuid::now_v7().to_string().into();
            cache.remember(&post, now);
        }
        assert!(!cache.by_id.contains_key(&first));
        assert_eq!(cache.by_id.len(), BOT_NOTICE_LIMIT);
    }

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
