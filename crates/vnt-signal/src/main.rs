//! The relay does not hold desktop passwords, SDP or reusable TURN credentials for viewers.
use anyhow::{ensure, Context, Result};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    routing::get,
    Router,
};
use base64::Engine;
use futures_util::SinkExt;
use hmac::{Hmac, Mac};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc;

type Sender = mpsc::Sender<Value>;
type Hub = Arc<Service>;
struct Service {
    db: Mutex<Connection>,
    online: Mutex<HashMap<String, Sender>>,
    viewers: Mutex<HashMap<String, (String, Sender)>>,
    ice: Vec<String>,
    secret: String,
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn id() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(format!("{:032x}", u128::from_ne_bytes(bytes)))
}
impl Service {
    fn new(db: Connection, ice: Vec<String>, secret: String) -> Result<Self> {
        db.execute_batch("CREATE TABLE IF NOT EXISTS devices(code TEXT PRIMARY KEY, digest TEXT NOT NULL, seen INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS redeemed(code TEXT NOT NULL, invitation TEXT NOT NULL, expires INTEGER NOT NULL, PRIMARY KEY(code, invitation));")?;
        Ok(Self {
            db: Mutex::new(db),
            online: Mutex::default(),
            viewers: Mutex::default(),
            ice,
            secret,
        })
    }
    fn register(&self, key: &str) -> Result<String> {
        ensure!(
            key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
            "设备身份无效"
        );
        let digest = format!("{:x}", Sha256::digest(key.as_bytes()));
        let code = digest[..12].to_uppercase();
        let n=self.db.lock().unwrap().execute("INSERT INTO devices(code,digest,seen) VALUES (?1,?2,?3) ON CONFLICT(code) DO UPDATE SET seen=excluded.seen WHERE digest=excluded.digest",params![code,digest,now() as i64])?;
        ensure!(n == 1, "设备码冲突");
        Ok(code)
    }
    fn redeem(&self, code: &str, invite: &str, expires: u64) -> Result<()> {
        ensure!(
            (now() + 1..=now() + 660).contains(&expires) && invite.len() == 64,
            "邀请已失效"
        );
        let db = self.db.lock().unwrap();
        db.execute("DELETE FROM redeemed WHERE expires <= ?1", [now() as i64])?;
        ensure!(
            db.execute(
                "INSERT OR IGNORE INTO redeemed VALUES (?1,?2,?3)",
                params![code, invite, expires as i64]
            )? == 1,
            "邀请已使用"
        );
        Ok(())
    }
    fn servers(&self, session: &str) -> Vec<Value> {
        let user = format!("{}:{session}", now() + 3600);
        let mut mac = Hmac::<sha1::Sha1>::new_from_slice(self.secret.as_bytes()).expect("HMAC key");
        mac.update(user.as_bytes());
        let password =
            base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
        self.ice
            .iter()
            .filter_map(|url| {
                if url.starts_with("stun:") {
                    Some(json!({"urls":[url]}))
                } else if !self.secret.is_empty()
                    && (url.starts_with("turn:") || url.starts_with("turns:"))
                {
                    Some(json!({"urls":[url],"username":user,"credential":password}))
                } else {
                    None
                }
            })
            .collect()
    }
}
async fn receive(ws: &mut WebSocket) -> Result<Option<Value>> {
    while let Some(message) = ws.recv().await {
        match message? {
            Message::Text(text) => {
                let m: Value = serde_json::from_str(&text)?;
                ensure!(m.is_object(), "无效消息");
                return Ok(Some(m));
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            Message::Close(_) => break,
            Message::Binary(_) => anyhow::bail!("无效消息"),
        }
    }
    Ok(None)
}
async fn send(ws: &mut WebSocket, m: Value) -> Result<()> {
    tokio::time::timeout(
        Duration::from_secs(8),
        ws.send(Message::Text(m.to_string().into())),
    )
    .await??;
    Ok(())
}
async fn host(hub: &Hub, ws: &mut WebSocket, key: &str) -> Result<()> {
    let code = hub.register(key)?;
    let (tx, mut rx) = mpsc::channel(128);
    {
        let mut hosts = hub.online.lock().unwrap();
        ensure!(!hosts.contains_key(&code), "设备已在线");
        hosts.insert(code.clone(), tx);
    }
    let result:Result<()>=async {
        send(ws,json!({"op":"registered","code":code})).await?;
        loop {tokio::select!{
            Some(message)=rx.recv()=>send(ws,message).await?,
            result=receive(ws)=>{
                let Some(mut m)=result? else {return Ok(())};
                if m["op"]=="ping" {send(ws,json!({"op":"pong"})).await?;continue}
                if m["op"]=="unbind" {hub.db.lock().unwrap().execute("DELETE FROM devices WHERE code=?1",[&code])?;return Ok(())}
                let sid=m["sid"].as_str().unwrap_or_default().to_string();
                let peer=hub.viewers.lock().unwrap().get(&sid).filter(|(target,_)|target==&code).map(|(_,tx)|tx.clone());
                let Some(peer)=peer else {continue};
                if m["op"]=="grant" {
                    if let Some(invite)=m["invite"].as_str(){
                        if hub.redeem(&code,invite,m["expires"].as_u64().unwrap_or(0)).is_err(){
                            let _=peer.try_send(json!({"op":"error","reason":"邀请已失效"}));continue
                        }
                    }
                    m["ice"]=json!(hub.servers(&sid));
                    send(ws,json!({"op":"ready","sid":sid,"ice":m["ice"]})).await?;
                }
                if peer.try_send(m).is_err(){hub.viewers.lock().unwrap().remove(&sid);}
            }
        }}
    }.await;
    hub.viewers
        .lock()
        .unwrap()
        .retain(|_, (target, _)| target != &code);
    hub.online.lock().unwrap().remove(&code);
    result
}
async fn viewer(hub: &Hub, ws: &mut WebSocket, hello: Value) -> Result<()> {
    let code = hello["code"].as_str().context("缺少设备码")?.to_uppercase();
    let host = hub
        .online
        .lock()
        .unwrap()
        .get(&code)
        .cloned()
        .context("设备未在线")?;
    let sid = id()?;
    let (tx, mut rx) = mpsc::channel(32);
    {
        let mut viewers = hub.viewers.lock().unwrap();
        ensure!(
            viewers
                .values()
                .filter(|(device, _)| device == &code)
                .count()
                < 16,
            "连接数超限"
        );
        viewers.insert(sid.clone(), (code, tx));
    }
    let result: Result<()> = async {
        host.try_send(json!({"op":"join","sid":sid,"kind":hello["kind"]}))?;
        let mut approved = false;
        let mut proved = false;
        let timeout = tokio::time::sleep(Duration::from_secs(25));
        tokio::pin!(timeout);
        loop {
            tokio::select! {
                _=&mut timeout,if !approved=>anyhow::bail!("认证超时"),
                m=rx.recv()=>{
                    let m=m.context("设备离线")?;
                    if m["op"]=="grant" {approved=true;}
                    let end=m["op"]=="error";
                    send(ws,m).await?;if end{return Ok(())}
                }
                msg=receive(ws)=>{
                    let Some(mut m)=msg? else {return Ok(())};
                    match m["op"].as_str(){
                        Some("proof") if !proved=>proved=true,
                        Some("offer"|"ice"|"bye"|"ping") if approved=>{},
                        _=>anyhow::bail!("无效的信令状态"),
                    }
                    m["sid"]=sid.clone().into();host.try_send(m)?;
                }
            }
        }
    }
    .await;
    hub.viewers.lock().unwrap().remove(&sid);
    let _ = host.try_send(json!({"op":"leave","sid":sid}));
    result
}
async fn dispatch(hub: Hub, mut ws: WebSocket) {
    let result: Result<()> = async {
        let Some(hello) = tokio::time::timeout(Duration::from_secs(8), receive(&mut ws)).await??
        else {
            return Ok(());
        };
        match hello["op"].as_str() {
            Some("register") => {
                host(&hub, &mut ws, hello["key"].as_str().context("缺少凭据")?).await
            }
            Some("connect") => viewer(&hub, &mut ws, hello).await,
            _ => anyhow::bail!("未知客户端"),
        }
    }
    .await;
    if result.is_err() {
        let _ = send(
            &mut ws,
            json!({"op":"error","reason":"设备不可用或连接已结束"}),
        )
        .await;
    }
    // A peer Close queues its reply. Finish flushing it after releasing the
    // device and viewer slots so a reconnect can register immediately.
    let _ = tokio::time::timeout(Duration::from_secs(2), ws.close()).await;
}
fn router(hub: Hub) -> Router {
    Router::new()
        .route(
            "/ws",
            get(|State(hub): State<Hub>, ws: WebSocketUpgrade| async move {
                ws.max_message_size(131072)
                    .max_frame_size(131072)
                    .on_upgrade(move |socket| dispatch(hub, socket))
            }),
        )
        .with_state(hub)
}
fn main() -> Result<()> {
    let _sentry = vnt_crash::init(env!("CARGO_BIN_NAME"));
    tokio::runtime::Runtime::new()?.block_on(serve())
}

async fn serve() -> Result<()> {
    let env = |key: &str, default: &str| std::env::var(key).unwrap_or_else(|_| default.into());
    let ice = env("ICE_URLS", "")
        .split(',')
        .map(|v| v.trim().to_string())
        .collect();
    let hub = Arc::new(Service::new(
        Connection::open(env("DATABASE", "signal.db"))?,
        ice,
        env("TURN_SECRET", ""),
    )?);
    axum::serve(
        tokio::net::TcpListener::bind(env("LISTEN", "127.0.0.1:8787")).await?,
        router(hub),
    )
    .await?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::{
        protocol::frame::coding::CloseCode, protocol::CloseFrame,
    };

    #[tokio::test]
    async fn close_reply_releases_device_before_reconnect() -> Result<()> {
        let hub = Arc::new(Service::new(
            Connection::open_in_memory()?,
            vec![],
            String::new(),
        )?);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("ws://{}/ws", listener.local_addr()?);
        let app = router(hub.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let key = "b".repeat(64);
        let register = json!({"op":"register", "key":key}).to_string();
        for _ in 0..2 {
            let (mut peer, _) = tokio_tungstenite::connect_async(&url).await?;
            peer.send(register.clone().into()).await?;
            let reply = peer.next().await.context("missing registration")??;
            assert_eq!(
                serde_json::from_str::<Value>(reply.to_text()?)?["op"],
                "registered"
            );
            let close = CloseFrame {
                code: CloseCode::Normal,
                reason: "done".into(),
            };
            peer.close(Some(close.clone())).await?;
            let reply = tokio::time::timeout(Duration::from_secs(3), peer.next())
                .await?
                .context("missing close reply")??;
            assert_eq!(
                reply,
                tokio_tungstenite::tungstenite::Message::Close(Some(close))
            );
            assert!(hub.online.lock().unwrap().is_empty());
        }
        server.abort();
        Ok(())
    }

    #[test]
    fn device_and_invitation_lifetimes() {
        let hub = Service::new(
            Connection::open_in_memory().unwrap(),
            vec!["turn:localhost".into()],
            "test".into(),
        )
        .unwrap();
        let key = "b".repeat(64);
        let code = hub.register(&key).unwrap();
        assert_eq!(code, hub.register(&key).unwrap());
        assert!(hub.redeem(&code, &key, now() - 1).is_err());
        hub.redeem(&code, &key, now() + 600).unwrap();
        assert!(hub.redeem(&code, &key, now() + 600).is_err());
        assert!(hub.servers("viewer")[0]["username"]
            .as_str()
            .unwrap()
            .ends_with(":viewer"));
    }
}
