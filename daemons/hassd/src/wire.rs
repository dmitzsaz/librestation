use super::{station::Station, Error, Peer, Voice};
use futures_util::{SinkExt, StreamExt};
use ls_ipc::{RpcError, RpcResult, Server};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, Semaphore};
use tokio::time::{interval, timeout};
use tokio_rustls::{server::TlsStream, TlsAcceptor};
use tokio_tungstenite::{
    accept_async_with_config,
    tungstenite::{protocol::WebSocketConfig, Message},
    WebSocketStream,
};

type Socket = WebSocketStream<TlsStream<TcpStream>>;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Bridge {
    pub api: Server,
    pub peer: Peer,
    pub station: Station,
    pub state: watch::Receiver<Value>,
    pub token: String,
}

async fn send(ws: &mut Socket, packet: Value) -> Result<(), Error> {
    timeout(IO_TIMEOUT, ws.send(Message::text(packet.to_string()))).await??;
    Ok(())
}

impl Bridge {
    pub async fn listen(
        self,
        listener: std::net::TcpListener,
        tls: TlsAcceptor,
    ) -> Result<(), Error> {
        let listener = TcpListener::from_std(listener)?;
        let bridge = Arc::new(self);
        let slots = Arc::new(Semaphore::new(4));
        loop {
            let (stream, _) = listener.accept().await?;
            let Ok(slot) = slots.clone().try_acquire_owned() else {
                continue;
            };
            let (bridge, tls) = (bridge.clone(), tls.clone());
            tokio::spawn(async move {
                let _slot = slot;
                if let Err(e) = bridge.connect(stream, tls).await {
                    log::debug!("connection closed: {e}");
                }
            });
        }
    }

    async fn connect(&self, stream: TcpStream, tls: TlsAcceptor) -> Result<(), Error> {
        let (mut ws, auth) = timeout(IO_TIMEOUT, async {
            stream.set_nodelay(true)?;
            let config = WebSocketConfig::default()
                .max_message_size(Some(256 * 1024))
                .max_frame_size(Some(256 * 1024));
            let mut ws = accept_async_with_config(tls.accept(stream).await?, Some(config)).await?;
            let msg = ws.next().await.ok_or("no auth")??;
            let auth: Value = serde_json::from_str(msg.to_text()?)?;
            Ok::<_, Error>((ws, auth))
        })
        .await??;
        if auth["type"] != "auth" || auth["token"] != self.token {
            send(&mut ws, json!({"type":"invalid_auth"})).await?;
            return Ok(());
        }
        send(&mut ws, json!({"type":"hello","version":1})).await?;
        if auth["probe"] == true {
            return Ok(());
        }

        let (tx, mut rx) = mpsc::channel(8);
        {
            let mut peer = self.peer.lock().unwrap();
            if peer.is_some() {
                return Err("already connected".into());
            }
            *peer = Some(tx);
            self.api.emit("hass.changed", json!({"connected":true}));
        }
        log::info!("Home Assistant connected");
        let mut pending = HashMap::new();
        let result = self.session(ws, &mut rx, &mut pending).await;
        {
            let mut peer = self.peer.lock().unwrap();
            peer.take();
            self.api.emit("hass.changed", json!({"connected":false}));
        }
        for v in pending.into_values() {
            self.reply(
                v,
                Err(RpcError::refused("connection lost, outcome unknown")),
            );
        }
        while let Ok(v) = rx.try_recv() {
            self.reply(v, Err(RpcError::refused("Home Assistant disconnected")));
        }
        log::info!("Home Assistant disconnected");
        result
    }

    fn reply(&self, v: Voice, result: RpcResult) {
        self.api.reply(v.client, v.request.id, result);
    }

    async fn session(
        &self,
        mut ws: Socket,
        rx: &mut mpsc::Receiver<Voice>,
        pending: &mut HashMap<u64, Voice>,
    ) -> Result<(), Error> {
        let mut state = self.state.clone();
        let snapshot = state.borrow_and_update().clone();
        send(&mut ws, json!({"type":"state","data":snapshot})).await?;
        let mut tick = interval(Duration::from_secs(1));
        let mut last_seen = Instant::now();
        let mut seq = 0u64;
        loop {
            let packet = tokio::select! {
                _ = tick.tick() => {
                    let elapsed = last_seen.elapsed().as_secs();
                    if elapsed >= 45 { return Err("heartbeat expired".into()); }
                    if elapsed == 20 || elapsed == 30 {
                        timeout(IO_TIMEOUT, ws.send(Message::Ping(Default::default()))).await??;
                    }
                    pending.retain(|_,v| {
                        if v.deadline > Instant::now() { return true; }
                        self.api.reply(v.client,v.request.id,Err(RpcError::refused("Home Assistant timeout, outcome unknown")));
                        false
                    });
                    continue;
                }
                Ok(()) = state.changed() => json!({"type":"state","data":*state.borrow_and_update()}),
                Some(v) = rx.recv() => {
                    if v.deadline <= Instant::now() || pending.len() >= 8 {
                        self.reply(v,Err(RpcError::refused("Home Assistant busy")));
                        continue;
                    }
                    seq += 1;
                    let req = json!({"type":"request","id":seq,"method":v.request.method,"params":v.request.params});
                    pending.insert(seq,v);
                    req
                }
                msg = ws.next() => {
                    last_seen = Instant::now();
                    let Some(msg) = msg else {break};
                    let text = match msg? {
                        Message::Text(t) => t,
                        Message::Close(_) => break,
                        _ => continue,
                    };
                    let r: Value = serde_json::from_str(&text)?;
                    let id = r["id"].as_u64().ok_or("missing id")?;
                    match r["type"].as_str() {
                        Some("result") => {
                            if let Some(v) = pending.remove(&id) {
                                let result = match r["error"].as_str() {
                                    Some(e) => Err(RpcError::refused(e)),
                                    None => Ok(r["result"].clone()),
                                };
                                self.reply(v,result);
                            }
                            continue;
                        }
                        Some("request") => {
                            let s = self.station.clone();
                            let result = tokio::task::spawn_blocking(move ||
                                s.command(r["method"].as_str().unwrap_or_default(),r["params"].clone())).await?;
                            match result {
                                Ok(v) => json!({"type":"result","id":id,"result":v}),
                                Err(e) => json!({"type":"result","id":id,"error":e.message}),
                            }
                        }
                        _ => return Err("unknown message".into()),
                    }
                }
            };
            send(&mut ws, packet).await?;
        }
        Ok(())
    }
}
