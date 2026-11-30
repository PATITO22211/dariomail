use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::response::sse::{Event, KeepAlive, Sse};
use futures::stream::{Stream, StreamExt};
use tokio::sync::broadcast;
use tracing::{info, warn};

use crate::jmap::JmapClient;

const BROADCAST_CAP: usize = 64;
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const KEEP_ALIVE: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubEvent {
    State(String),
    Ping,
}

#[derive(Clone)]
pub struct EventHub {
    tx: broadcast::Sender<HubEvent>,
}

impl EventHub {
    pub fn inert() -> Arc<Self> {
        let (tx, _) = broadcast::channel(BROADCAST_CAP);
        Arc::new(Self { tx })
    }

    pub fn start(jmap: Arc<JmapClient>) -> Arc<Self> {
        let hub = Self::inert();
        let worker = hub.clone();
        tokio::spawn(async move {
            worker.run_upstream(jmap).await;
        });
        hub
    }

    pub fn subscribe(&self) -> broadcast::Receiver<HubEvent> {
        self.tx.subscribe()
    }

    pub fn publish(&self, event: HubEvent) {
        let _ = self.tx.send(event);
    }

    pub fn subscriber_stream(
        &self,
    ) -> Sse<impl Stream<Item = Result<Event, Infallible>> + Send + 'static> {
        let rx = self.subscribe();
        let stream = futures::stream::unfold(rx, |mut rx| async move {
            match rx.recv().await {
                Ok(event) => Some((Ok(to_sse(&event)), rx)),
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    Some((Ok(to_sse(&HubEvent::State("{}".into()))), rx))
                }
                Err(broadcast::error::RecvError::Closed) => None,
            }
        });
        Sse::new(stream).keep_alive(KeepAlive::new().interval(KEEP_ALIVE).text("ping"))
    }

    async fn run_upstream(&self, jmap: Arc<JmapClient>) {
        let mut backoff = INITIAL_BACKOFF;
        loop {
            match jmap.open_events().await {
                Ok(response) => {
                    info!("canal JMAP de cambios abierto");
                    backoff = INITIAL_BACKOFF;
                    if let Err(err) = self.forward_stream(response).await {
                        warn!("se cerró el canal JMAP de cambios: {err}");
                    }
                }
                Err(err) => {
                    warn!("no se pudo abrir el canal JMAP de cambios: {err}");
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    async fn forward_stream(&self, response: reqwest::Response) -> Result<(), String> {
        let mut stream = response.bytes_stream();
        let mut buffer = String::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|err| err.to_string())?;
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            for event in take_events(&mut buffer) {
                if matches!(event, HubEvent::Ping) {
                    continue;
                }
                self.publish(event);
            }
        }
        Err("el flujo terminó".into())
    }
}

fn to_sse(event: &HubEvent) -> Event {
    match event {
        HubEvent::State(data) => Event::default().event("state").data(data.clone()),
        HubEvent::Ping => Event::default().event("ping").data("ping"),
    }
}

fn take_events(buffer: &mut String) -> Vec<HubEvent> {
    let mut out = Vec::new();
    loop {
        let some = buffer
            .find("\r\n\r\n")
            .map(|idx| (idx, 4))
            .or_else(|| buffer.find("\n\n").map(|idx| (idx, 2)));
        let Some((idx, sep)) = some else {
            break;
        };
        let raw = buffer[..idx].to_string();
        buffer.drain(..idx + sep);
        if let Some(event) = parse_sse_block(&raw) {
            out.push(event);
        }
    }
    out
}

fn parse_sse_block(block: &str) -> Option<HubEvent> {
    let mut event = "message".to_string();
    let mut data = String::new();
    for line in block.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            event = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.trim_start());
        }
    }
    match event.as_str() {
        "ping" => Some(HubEvent::Ping),
        "state" | "message" => {
            if data.is_empty() && event == "message" {
                None
            } else {
                Some(HubEvent::State(if data.is_empty() {
                    "{}".into()
                } else {
                    data
                }))
            }
        }
        _ if !data.is_empty() => Some(HubEvent::State(data)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_state_and_ignores_comments() {
        let mut buffer =
            ": keep-alive\n\nevent: state\ndata: {\"changed\":true}\n\npartial".to_string();
        let events = take_events(&mut buffer);
        assert_eq!(events, vec![HubEvent::State("{\"changed\":true}".into())]);
        assert_eq!(buffer, "partial");
    }

    #[tokio::test]
    async fn fans_out_to_every_subscriber() {
        let hub = EventHub::inert();
        let mut first = hub.subscribe();
        let mut second = hub.subscribe();
        hub.publish(HubEvent::State("{\"a\":1}".into()));
        assert_eq!(
            first.recv().await.unwrap(),
            HubEvent::State("{\"a\":1}".into())
        );
        assert_eq!(
            second.recv().await.unwrap(),
            HubEvent::State("{\"a\":1}".into())
        );
    }
}
