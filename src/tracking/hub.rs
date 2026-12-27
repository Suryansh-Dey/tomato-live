//! One Redis subscription connection per server, shared by every open stream.
//!
//! The hub subscribes to a channel when its first watcher arrives and leaves when the last one
//! goes. So each server hears only about the orders its own clients are watching, and more
//! servers can be added without each hearing everything.

use std::{collections::HashMap, sync::Arc, time::Duration};

use futures::StreamExt;
use tokio::sync::{broadcast, mpsc, oneshot};

/// Messages a slow client may fall behind before it skips to the newest.
const BACKLOG: usize = 32;

enum Command {
    Join { channel: String, reply: oneshot::Sender<broadcast::Receiver<Arc<str>>> },
    Leave { channel: String },
}

#[derive(Clone)]
pub struct Hub(mpsc::UnboundedSender<Command>);

/// A place in a channel, given up when dropped.
pub struct Subscription {
    channel: String,
    messages: broadcast::Receiver<Arc<str>>,
    hub: Hub,
}

impl Subscription {
    /// The next message. `None` if some were missed, so the watcher should look for itself.
    pub async fn next(&mut self) -> Option<Arc<str>> {
        match self.messages.recv().await {
            Ok(message) => Some(message),
            Err(broadcast::error::RecvError::Lagged(_)) => None,
            // The server is stopping. The stream ends by itself, so there is nothing to say.
            Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let _ = self.hub.0.send(Command::Leave { channel: std::mem::take(&mut self.channel) });
    }
}

struct Room {
    sender: broadcast::Sender<Arc<str>>,
    watchers: usize,
}

impl Hub {
    pub fn start(client: redis::Client) -> Self {
        let (commands, inbox) = mpsc::unbounded_channel();
        tokio::spawn(run(client, inbox));
        Self(commands)
    }

    /// Returns once Redis has confirmed the subscription, so nothing published after this is
    /// missed.
    pub async fn join(&self, channel: String) -> anyhow::Result<Subscription> {
        let (reply, joined) = oneshot::channel();
        self.0.send(Command::Join { channel: channel.clone(), reply })?;
        let messages = tokio::time::timeout(Duration::from_secs(5), joined).await??;
        Ok(Subscription { channel, messages, hub: self.clone() })
    }
}

async fn run(client: redis::Client, mut inbox: mpsc::UnboundedReceiver<Command>) {
    let mut rooms: HashMap<String, Room> = HashMap::new();
    loop {
        match serve(&client, &mut inbox, &mut rooms).await {
            Ok(()) => return,
            Err(error) => {
                tracing::warn!(%error, "the tracking subscription dropped, reconnecting");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

/// Runs until the connection drops, or every handle to the hub is gone.
async fn serve(
    client: &redis::Client,
    inbox: &mut mpsc::UnboundedReceiver<Command>,
    rooms: &mut HashMap<String, Room>,
) -> redis::RedisResult<()> {
    let (mut sink, mut stream) = client.get_async_pubsub().await?.split();
    for (channel, room) in &*rooms {
        sink.subscribe(channel).await?;
        // Something may have changed while the connection was down.
        let _ = room.sender.send("{}".into());
    }
    loop {
        tokio::select! {
            message = stream.next() => {
                let Some(message) = message else {
                    return Err(std::io::Error::other("the connection closed").into());
                };
                if let Some(room) = rooms.get(message.get_channel_name()) {
                    let _ = room.sender.send(message.get_payload::<String>()?.into());
                }
            }
            command = inbox.recv() => match command {
                None => return Ok(()),
                Some(Command::Join { channel, reply }) => {
                    if !rooms.contains_key(&channel) {
                        sink.subscribe(&channel).await?;
                        let room = Room { sender: broadcast::channel(BACKLOG).0, watchers: 0 };
                        rooms.insert(channel.clone(), room);
                    }
                    if let Some(room) = rooms.get_mut(&channel) {
                        // If the watcher gave up meanwhile, it can't leave later, so isn't counted.
                        if reply.send(room.sender.subscribe()).is_ok() {
                            room.watchers += 1;
                        }
                    }
                }
                Some(Command::Leave { channel }) => {
                    if let Some(room) = rooms.get_mut(&channel) {
                        room.watchers = room.watchers.saturating_sub(1);
                        if room.watchers == 0 {
                            rooms.remove(&channel);
                            sink.unsubscribe(&channel).await?;
                        }
                    }
                }
            }
        }
    }
}
