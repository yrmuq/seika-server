use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use uuid::Uuid;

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

#[derive(Clone)]
pub struct WsHub {
    origin: Uuid,
    connections: std::sync::Arc<DashMap<Uuid, Vec<(Uuid, mpsc::Sender<String>)>>>,
    redis_client: Option<redis::Client>,
}

impl WsHub {
    pub fn new(redis_url: Option<&str>) -> Self {
        let redis_client = redis_url.and_then(|u| redis::Client::open(u).ok());
        let hub = Self {
            origin: Uuid::now_v7(),
            connections: std::sync::Arc::new(DashMap::new()),
            redis_client,
        };
        if let Some(client) = hub.redis_client.clone() {
            let subscriber_hub = hub.clone();
            tokio::spawn(async move {
                subscriber_hub.run_redis_subscriber(client).await;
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
        (conn_id, rx)
    }

    pub fn unregister(&self, user_id: Uuid, conn_id: Uuid) {
        self.connections.remove_if_mut(&user_id, |_, list| {
            list.retain(|(id, _)| *id != conn_id);
            list.is_empty()
        });
    }

    pub fn disconnect(&self, user: Uuid) {
        self.connections.remove(&user);
    }

    pub fn is_online(&self, user_id: Uuid) -> bool {
        self.connections
            .get(&user_id)
            .map(|l| !l.is_empty())
            .unwrap_or(false)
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
            let Ok(raw) = serde_json::to_string(&envelope) else {
                return;
            };
            let publish = async {
                let mut conn = client.get_multiplexed_async_connection().await?;
                redis::cmd("PUBLISH")
                    .arg("seika:ws:events")
                    .arg(raw)
                    .query_async::<i64>(&mut conn)
                    .await
            };
            if !matches!(
                tokio::time::timeout(std::time::Duration::from_secs(2), publish).await,
                Ok(Ok(_))
            ) {
                tracing::warn!("Remote event delivery unavailable");
            }
        }
    }

    fn deliver_local(&self, targets: &[Uuid], event: &WsEvent) {
        let Ok(raw) = serde_json::to_string(event) else {
            return;
        };
        for user_id in targets {
            self.connections.remove_if_mut(user_id, |_, list| {
                list.retain(|(_, tx)| tx.try_send(raw.clone()).is_ok());
                list.is_empty()
            });
        }
    }

    async fn run_redis_subscriber(&self, client: redis::Client) {
        use futures_util::StreamExt;
        loop {
            match client.get_async_pubsub().await {
                Ok(mut pubsub) => {
                    if pubsub.subscribe("seika:ws:events").await.is_ok() {
                        let targets: Vec<_> = self.connections.iter().map(|e| *e.key()).collect();
                        self.deliver_local(
                            &targets,
                            &WsEvent {
                                event_type: "sync.required".into(),
                                payload: serde_json::json!({}),
                            },
                        );
                        let mut stream = pubsub.on_message();
                        while let Some(msg) = stream.next().await {
                            if let Ok(payload) = msg.get_payload::<String>() {
                                if let Ok(env) = serde_json::from_str::<BusEnvelope>(&payload)
                                    && env.origin != self.origin
                                {
                                    self.deliver_local(&env.targets, &env.event);
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "redis pubsub unavailable, falling back to local ws");
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn slow_reader_does_not_block_another_connection() {
        let hub = WsHub::new(None);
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
}
