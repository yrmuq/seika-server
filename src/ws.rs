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
    targets: Vec<Uuid>,
    event: WsEvent,
}

#[derive(Clone)]
pub struct WsHub {
    connections: std::sync::Arc<DashMap<Uuid, Vec<(Uuid, mpsc::UnboundedSender<String>)>>>,
    redis_client: Option<redis::Client>,
}

impl WsHub {
    pub fn new(redis_url: Option<&str>) -> Self {
        let redis_client = redis_url.and_then(|u| redis::Client::open(u).ok());
        let hub = Self {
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

    pub fn register(&self, user_id: Uuid) -> (Uuid, mpsc::UnboundedReceiver<String>) {
        let conn_id = Uuid::now_v7();
        let (tx, rx) = mpsc::unbounded_channel();
        self.connections
            .entry(user_id)
            .or_default()
            .push((conn_id, tx));
        (conn_id, rx)
    }

    pub fn unregister(&self, user_id: Uuid, conn_id: Uuid) {
        if let Some(mut list) = self.connections.get_mut(&user_id) {
            list.retain(|(id, _)| *id != conn_id);
            if list.is_empty() {
                drop(list);
                self.connections.remove(&user_id);
            }
        }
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
        if let Some(client) = &self.redis_client {
            if let Ok(mut conn) = client.get_multiplexed_async_connection().await {
                let envelope = BusEnvelope {
                    targets: targets.to_vec(),
                    event: event.clone(),
                };
                if let Ok(raw) = serde_json::to_string(&envelope) {
                    let res: Result<(), _> = redis::cmd("PUBLISH")
                        .arg("seika:ws:events")
                        .arg(raw)
                        .query_async(&mut conn)
                        .await;
                    if res.is_ok() {
                        return;
                    }
                }
            }
        }
        self.deliver_local(targets, &event);
    }

    fn deliver_local(&self, targets: &[Uuid], event: &WsEvent) {
        let Ok(raw) = serde_json::to_string(event) else {
            return;
        };
        for user_id in targets {
            if let Some(list) = self.connections.get(user_id) {
                for (_, tx) in list.iter() {
                    let _ = tx.send(raw.clone());
                }
            }
        }
    }

    async fn run_redis_subscriber(&self, client: redis::Client) {
        use futures_util::StreamExt;
        loop {
            match client.get_async_pubsub().await {
                Ok(mut pubsub) => {
                    if pubsub.subscribe("seika:ws:events").await.is_ok() {
                        let mut stream = pubsub.on_message();
                        while let Some(msg) = stream.next().await {
                            if let Ok(payload) = msg.get_payload::<String>() {
                                if let Ok(env) = serde_json::from_str::<BusEnvelope>(&payload) {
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
