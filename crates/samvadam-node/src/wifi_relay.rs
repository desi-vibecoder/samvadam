use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use samvadam_core::{MeshRouter, OutboundFrame, RouterEvent, TransportKind};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use tokio::net::UdpSocket;
use tokio::sync::{broadcast, mpsc, Mutex};
use tower_http::cors::CorsLayer;
use tower_http::services::ServeDir;

pub struct RelayState {
    pub router: Mutex<MeshRouter>,
    pub clients: Mutex<HashMap<String, mpsc::UnboundedSender<Vec<u8>>>>,
    pub udp: Option<Arc<UdpSocket>>,
    pub udp_port: u16,
    /// Frames for everyone connected over Bluetooth.
    pub ble: broadcast::Sender<Vec<u8>>,
}

pub fn now_secs() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0)
}

pub async fn dispatch_node_outbound(state: &Arc<RelayState>, frames: Vec<OutboundFrame>) {
    let clients = state.clients.lock().await;
    for frame in frames {
        match frame.transport {
            TransportKind::Wifi => {}
            TransportKind::Bluetooth => {
                // A notification reaches every connected device, the original sender included.
                // It ignores the copy, because it has seen that message already.
                let _ = state.ble.send(frame.bytes);
                continue;
            }
            TransportKind::Sound => continue,
        }
        for (link_id, tx) in clients.iter() {
            if frame.exclude_link.as_deref() == Some(link_id.as_str()) {
                continue;
            }
            let _ = tx.send(frame.bytes.clone());
        }
        if frame.exclude_link.as_deref() != Some("udp-lan") {
            if let Some(udp) = &state.udp {
                let bcast = SocketAddr::from(([255, 255, 255, 255], state.udp_port));
                let _ = udp.send_to(&frame.bytes, bcast).await;
            }
        }
    }
}

pub fn log_events(events: &[RouterEvent]) {
    for ev in events {
        match ev {
            RouterEvent::PeerUpdated(p) => {
                println!(
                    "[peer] {} (@{}) hops={} via {:?}",
                    p.nick,
                    p.peer_id.short_hex(),
                    p.hops,
                    p.transports_seen
                );
            }
            RouterEvent::ChannelMessage {
                from,
                nick,
                channel,
                text,
                transport,
                hops,
                ..
            } => {
                println!(
                    "[{channel}] <{nick}@{}> {text} [{}:{}h]",
                    from.short_hex(),
                    transport.short_tag(),
                    hops
                );
            }
            RouterEvent::PrivateMessage {
                from,
                nick,
                text,
                transport,
                hops,
                forward_secret,
                ..
            } => {
                let sec = if *forward_secret { "FS" } else { "E2EE" };
                println!(
                    "[PM:{sec}] <{nick}@{}> {text} [{}:{}h]",
                    from.short_hex(),
                    transport.short_tag(),
                    hops
                );
            }
            RouterEvent::DeliveryAck { from, .. } => {
                println!("[ack] delivered PM to @{}", from.short_hex());
            }
            RouterEvent::SystemNotice(msg) => println!("[sys] {msg}"),
        }
    }
}

/// Feeds one received frame to the router and passes on whatever comes out.
pub async fn handle_frame(state: &Arc<RelayState>, kind: TransportKind, link: &str, data: &[u8]) {
    let outcome = {
        let mut r = state.router.lock().await;
        r.on_incoming_bytes(now_secs(), kind, Some(link), data)
    };
    log_events(&outcome.events);
    dispatch_node_outbound(state, outcome.outbound).await;
}

/// With `web`, the node also serves the built web app. A page opened from here may use `/ws`,
/// which browsers refuse to a page opened from an https site.
pub fn build_app(state: Arc<RelayState>, web: Option<&Path>) -> Router {
    let app = Router::new()
        .route("/ws", get(ws_handler))
        .route("/relay", get(|| async { "samvadam-node" }));
    let app = match web {
        // Trunk builds the app for /samvadam/ unless told otherwise.
        Some(dir) => app
            .nest_service("/samvadam", ServeDir::new(dir))
            .fallback_service(ServeDir::new(dir)),
        None => app.route(
            "/",
            get(|| async { "Samvadam Wi-Fi Mesh Relay active. Connect via /ws." }),
        ),
    };
    app.layer(CorsLayer::permissive()).with_state(state)
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<RelayState>>,
) -> impl IntoResponse {
    ws.on_upgrade(|socket| handle_ws_client(socket, state))
}

async fn handle_ws_client(socket: WebSocket, state: Arc<RelayState>) {
    let link_id = format!("ws-{}", rand_id());
    let (mut sender, mut receiver) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();

    state.clients.lock().await.insert(link_id.clone(), tx);
    println!("[wifi] client connected: {link_id}");

    // Send our announce directly to the newly connected client
    let ann_frames = {
        let mut r = state.router.lock().await;
        r.send_announce(now_secs())
    };
    dispatch_node_outbound(&state, ann_frames).await;

    let write_task = tokio::spawn(async move {
        while let Some(bytes) = rx.recv().await {
            if sender.send(Message::Binary(bytes.into())).await.is_err() {
                break;
            }
        }
    });

    while let Some(Ok(msg)) = receiver.next().await {
        if let Message::Binary(data) = msg {
            handle_frame(&state, TransportKind::Wifi, &link_id, &data).await;
        }
    }

    state.clients.lock().await.remove(&link_id);
    write_task.abort();
    println!("[wifi] client disconnected: {link_id}");
}

pub async fn spawn_udp_lan_loop(state: Arc<RelayState>) {
    let Some(udp) = state.udp.clone() else {
        return;
    };
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65_535];
        while let Ok((len, _addr)) = udp.recv_from(&mut buf).await {
            handle_frame(&state, TransportKind::Wifi, "udp-lan", &buf[..len]).await;
        }
    });
}

fn rand_id() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(1)
}
