//! Chrome DevTools Protocol over the browser's unix socket.
use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

/// Longest wait for one command's response.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// The largest message the browser may send, such as a whole page's HTML.
const MAX_MESSAGE: usize = 64 << 20;

#[derive(Clone, Debug)]
pub struct Event {
    pub method: String,
    pub params: Value,
    /// The flattened target session the event belongs to.
    pub session: Option<String>,
}

/// Events every one of which must be answered, so they skip the lossy broadcast.
const PAUSED: &str = "Fetch.requestPaused";

type Pending = Arc<Mutex<Option<HashMap<u64, oneshot::Sender<Result<Value>>>>>>;

/// One CDP connection; Lightpanda gives each connection its own browser context.
pub struct Client {
    outgoing: mpsc::UnboundedSender<Message>,
    pending: Pending,
    next: Arc<AtomicU64>,
    events: broadcast::Sender<Event>,
    paused: Mutex<Option<mpsc::UnboundedReceiver<Event>>>,
}

/// Sends commands without awaiting their responses, from tasks that do not own the client.
#[derive(Clone)]
pub struct Sender {
    outgoing: mpsc::UnboundedSender<Message>,
    next: Arc<AtomicU64>,
}

impl Sender {
    pub fn send(&self, session: Option<&str>, method: &str, params: Value) {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut message = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session {
            message["sessionId"] = session.into();
        }
        let _ = self
            .outgoing
            .send(Message::Text(message.to_string().into()));
    }
}

impl Client {
    pub async fn connect(
        socket: &Path,
        log: Arc<super::Log>,
        verbose_console: bool,
    ) -> Result<Self> {
        let stream = tokio::net::UnixStream::connect(socket)
            .await
            .with_context(|| format!("Cannot connect to {}", socket.display()))?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let (socket, _) =
            tokio_tungstenite::client_async_with_config("ws://localhost/", stream, Some(config))
                .await
                .context("CDP handshake failed")?;
        let (mut sink, mut stream) = socket.split();
        let (outgoing, mut queue) = mpsc::unbounded_channel::<Message>();
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let (events, _) = broadcast::channel(1024);
        let (paused_sender, paused) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(message) = queue.recv().await {
                if sink.send(message).await.is_err() {
                    break;
                }
            }
        });
        let (reader_pending, reader_events) = (Arc::clone(&pending), events.clone());
        tokio::spawn(async move {
            while let Some(Ok(message)) = stream.next().await {
                let Message::Text(text) = message else {
                    continue;
                };
                let Ok(mut message) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if let Some(id) = message["id"].as_u64() {
                    let result = match message.get("error") {
                        Some(error) => Err(anyhow!(
                            "{}",
                            error["message"].as_str().unwrap_or("CDP error")
                        )),
                        None => Ok(message["result"].take()),
                    };
                    let sender = reader_pending
                        .lock()
                        .expect("pending")
                        .as_mut()
                        .and_then(|pending| pending.remove(&id));
                    if let Some(sender) = sender {
                        let _ = sender.send(result);
                    }
                } else if let Some(method) = message["method"].as_str().map(str::to_owned) {
                    let event = Event {
                        session: message["sessionId"].as_str().map(str::to_owned),
                        params: message["params"].take(),
                        method,
                    };
                    // Each connection owns one browser session. Record diagnostics as they
                    // arrive, including while the caller is between step batches.
                    match event.method.as_str() {
                        "Runtime.exceptionThrown" => {
                            log.page_error(&event.params["exceptionDetails"])
                        }
                        "Runtime.consoleAPICalled" => log.console(&event.params, verbose_console),
                        PAUSED => {
                            let _ = paused_sender.send(event);
                        }
                        _ => {
                            let _ = reader_events.send(event);
                        }
                    }
                }
            }
            // Fails the calls in flight and every later one.
            reader_pending.lock().expect("pending").take();
        });
        Ok(Self {
            outgoing,
            pending,
            next: Arc::new(AtomicU64::new(1)),
            events,
            paused: Mutex::new(Some(paused)),
        })
    }

    pub fn sender(&self) -> Sender {
        Sender {
            outgoing: self.outgoing.clone(),
            next: Arc::clone(&self.next),
        }
    }

    /// Paused requests of every target, in order, for the one task answering them; it ends when
    /// the connection closes.
    pub fn paused(&self) -> Option<mpsc::UnboundedReceiver<Event>> {
        self.paused.lock().expect("paused").take()
    }

    /// Events from now on, of every target.
    pub fn events(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub async fn call(&self, session: Option<&str>, method: &str, params: Value) -> Result<Value> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .expect("pending")
            .as_mut()
            .context("Browser connection closed")?
            .insert(id, sender);
        let mut message = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session {
            message["sessionId"] = session.into();
        }
        if self
            .outgoing
            .send(Message::Text(message.to_string().into()))
            .is_err()
        {
            bail!("Browser connection closed");
        }
        match tokio::time::timeout(CALL_TIMEOUT, receiver).await {
            Ok(Ok(result)) => result.with_context(|| format!("{method} failed")),
            Ok(Err(_)) => bail!("Browser connection closed"),
            Err(_) => {
                if let Some(pending) = self.pending.lock().expect("pending").as_mut() {
                    pending.remove(&id);
                }
                bail!("{method} timed out")
            }
        }
    }

    pub fn closed(&self) -> bool {
        self.pending.lock().expect("pending").is_none()
    }
}
