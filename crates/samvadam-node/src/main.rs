mod ble_mesh;
mod wifi_relay;

use clap::Parser;
use samvadam_core::{
    parse_input, Identity, IrcCommand, MeshRouter, TransportKind, TransportMode, HELP_TEXT,
};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{self, AsyncBufReadExt, BufReader};
use tokio::net::UdpSocket;
use tokio::sync::Mutex;
use wifi_relay::{
    build_app, dispatch_node_outbound, log_events, now_secs, spawn_udp_lan_loop, RelayState,
};

#[derive(Parser, Debug)]
#[command(
    name = "samvadam-node",
    about = "Native Samvadam Wi-Fi/BLE mesh relay & IRC node"
)]
struct Args {
    #[arg(long, default_value = "node")]
    nick: String,
    #[arg(long, default_value_t = 8765)]
    port: u16,
    #[arg(long, default_value_t = 8766)]
    udp_port: u16,
    #[arg(long, default_value = "wifi")]
    mode: String,
    #[arg(long, default_value_t = false)]
    no_udp: bool,
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let id = Identity::generate(&args.nick);
    let mut router = MeshRouter::new(id);
    router.set_transport_available(TransportKind::Wifi, true);
    if let Some(m) = TransportMode::parse_str(&args.mode) {
        router.set_mode(m);
    }

    println!(
        "Samvadam native node started: {}@{} (mode: {})",
        router.identity.nick,
        router.identity.peer_id.short_hex(),
        router.mode.label()
    );

    let udp = if args.no_udp {
        None
    } else {
        match UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], args.udp_port))).await {
            Ok(sock) => {
                let _ = sock.set_broadcast(true);
                println!(
                    "[wifi] UDP LAN discovery listening on 0.0.0.0:{}",
                    args.udp_port
                );
                Some(Arc::new(sock))
            }
            Err(e) => {
                println!("[wifi] UDP bind skipped ({e})");
                None
            }
        }
    };

    let state = Arc::new(RelayState {
        router: Mutex::new(router),
        clients: Mutex::new(HashMap::new()),
        udp,
        udp_port: args.udp_port,
    });

    spawn_udp_lan_loop(state.clone()).await;
    let _ = ble_mesh::start_ble_scanner().await;

    let app = build_app(state.clone());
    let addr = SocketAddr::from(([0, 0, 0, 0], args.port));
    println!(
        "[wifi] WebSocket hotspot relay listening on ws://0.0.0.0:{}/ws",
        args.port
    );
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("failed to bind TCP port");

    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let ann_state = state.clone();
    tokio::spawn(async move {
        loop {
            let frames = ann_state.router.lock().await.send_announce(now_secs());
            dispatch_node_outbound(&ann_state, frames).await;
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
        }
    });

    let resend_state = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let out = resend_state.router.lock().await.poll_resends(now_secs());
            log_events(&out.events);
            dispatch_node_outbound(&resend_state, out.outbound).await;
        }
    });

    println!("Type messages or /help for IRC commands:");
    let mut lines = BufReader::new(io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Some(cmd) = parse_input(&line) else {
            continue;
        };
        let now = now_secs();
        match cmd {
            IrcCommand::Nick(n) => {
                let frames = {
                    let mut r = state.router.lock().await;
                    r.identity.nick = n.clone();
                    r.send_announce(now)
                };
                println!("[sys] nick -> {n}");
                dispatch_node_outbound(&state, frames).await;
            }
            IrcCommand::Who => {
                let r = state.router.lock().await;
                for p in r.reachable_peers(now) {
                    println!(
                        "  {} (@{}) hops={} via {:?}",
                        p.nick,
                        p.peer_id.short_hex(),
                        p.hops,
                        p.transports_seen
                    );
                }
            }
            IrcCommand::Msg { target, text } => {
                let outcome = {
                    let mut r = state.router.lock().await;
                    if let Some(pid) = r.resolve_peer(&target) {
                        r.send_private(now, pid, &text)
                    } else {
                        println!("[sys] unknown peer '{target}'");
                        continue;
                    }
                };
                log_events(&outcome.events);
                dispatch_node_outbound(&state, outcome.outbound).await;
            }
            IrcCommand::Slap(target) => {
                let frames = {
                    let mut r = state.router.lock().await;
                    let ch = r.active_channel.clone();
                    r.send_public(
                        now,
                        &ch,
                        &format!("* slaps {target} around a bit with a large trout *"),
                    )
                };
                dispatch_node_outbound(&state, frames).await;
            }
            IrcCommand::Mode(m) => {
                state.router.lock().await.set_mode(m);
                println!("[sys] mode -> {}", m.label());
            }
            IrcCommand::Join(ch) => {
                state.router.lock().await.active_channel = ch.clone();
                println!("[sys] channel -> {ch}");
            }
            IrcCommand::Wipe => {
                state.router.lock().await.wipe();
                println!("[sys] panic wipe complete");
            }
            IrcCommand::Help => println!("{HELP_TEXT}"),
            IrcCommand::SendText(text) => {
                let frames = {
                    let mut r = state.router.lock().await;
                    let ch = r.active_channel.clone();
                    r.send_public(now, &ch, &text)
                };
                dispatch_node_outbound(&state, frames).await;
            }
            IrcCommand::Clear => print!("\x1B[2J\x1B[1;1H"),
            IrcCommand::Unknown(err) => println!("[sys] {err}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use samvadam_core::RouterEvent;

    #[tokio::test]
    async fn relay_state_routes_public_message_between_mock_clients() {
        let mut r = MeshRouter::new(Identity::generate("hub"));
        r.set_transport_available(TransportKind::Wifi, true);

        let state = Arc::new(RelayState {
            router: Mutex::new(r),
            clients: Mutex::new(HashMap::new()),
            udp: None,
            udp_port: 0,
        });

        let (tx_a, mut rx_a) = mpsc_channel();
        let (tx_b, mut rx_b) = mpsc_channel();
        {
            let mut clients = state.clients.lock().await;
            clients.insert("link-a".into(), tx_a);
            clients.insert("link-b".into(), tx_b);
        }

        let mut alice = MeshRouter::new(Identity::generate("alice"));
        alice.set_transport_available(TransportKind::Wifi, true);
        alice.set_mode(TransportMode::WifiOnly);
        let frames = alice.send_public(100, "#mesh", "hello hotspot!");

        let outcome = {
            let mut hub = state.router.lock().await;
            hub.on_incoming_bytes(101, TransportKind::Wifi, Some("link-a"), &frames[0].bytes)
        };
        dispatch_node_outbound(&state, outcome.outbound).await;

        assert!(rx_a.try_recv().is_err());
        let relayed = rx_b
            .recv()
            .await
            .expect("link-b should receive relayed packet");
        let mut bob = MeshRouter::new(Identity::generate("bob"));
        let bob_res = bob.on_incoming_bytes(102, TransportKind::Wifi, Some("hub"), &relayed);
        assert!(bob_res.events.iter().any(|e| matches!(
            e,
            RouterEvent::ChannelMessage { text, .. } if text == "hello hotspot!"
        )));
    }

    fn mpsc_channel() -> (
        tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
        tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    ) {
        tokio::sync::mpsc::unbounded_channel()
    }
}
