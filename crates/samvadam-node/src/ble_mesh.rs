//! Bluetooth side of the node. Browsers can only connect to a Bluetooth device, they cannot be
//! one, so the node offers the Samvadam service and passes messages between everyone connected.

use crate::wifi_relay::RelayState;
use std::sync::Arc;

pub const SERVICE_UUID: &str = "7b5a0001-9e1c-4f8b-9a2d-4c8e1b0d0001";

#[cfg(all(feature = "ble", target_os = "linux"))]
mod server {
    use super::SERVICE_UUID;
    use crate::wifi_relay::{dispatch_node_outbound, handle_frame, now_secs, RelayState};
    use bluer::adv::{Advertisement, AdvertisementHandle};
    use bluer::gatt::local::{
        Application, ApplicationHandle, Characteristic, CharacteristicNotify,
        CharacteristicNotifyMethod, CharacteristicWrite, CharacteristicWriteMethod, Service,
    };
    use bluer::Uuid;
    use futures_util::FutureExt;
    use samvadam_core::TransportKind;
    use std::sync::Arc;
    use tokio::sync::broadcast::error::RecvError;

    /// Browsers write to this one.
    const TX_CHAR_UUID: &str = "7b5a0001-9e1c-4f8b-9a2d-4c8e1b0d0002";
    /// Browsers listen for notifications on this one.
    const RX_CHAR_UUID: &str = "7b5a0001-9e1c-4f8b-9a2d-4c8e1b0d0003";

    fn uuid(s: &str) -> Uuid {
        Uuid::parse_str(s).expect("valid UUID constant")
    }

    /// The service disappears when this is dropped.
    pub struct BleServer {
        _session: bluer::Session,
        _app: ApplicationHandle,
        _adv: AdvertisementHandle,
    }

    pub async fn start(state: Arc<RelayState>, nick: &str) -> bluer::Result<BleServer> {
        let session = bluer::Session::new().await?;
        let adapter = session.default_adapter().await?;
        adapter.set_powered(true).await?;

        let from_browser = state.clone();
        let write = Characteristic {
            uuid: uuid(TX_CHAR_UUID),
            write: Some(CharacteristicWrite {
                write: true,
                write_without_response: true,
                method: CharacteristicWriteMethod::Fun(Box::new(move |data, req| {
                    let state = from_browser.clone();
                    async move {
                        let link = format!("ble-{}", req.device_address);
                        handle_frame(&state, TransportKind::Bluetooth, &link, &data).await;
                        Ok(())
                    }
                    .boxed()
                })),
                ..Default::default()
            }),
            ..Default::default()
        };

        let to_browser = state.clone();
        let notify = Characteristic {
            uuid: uuid(RX_CHAR_UUID),
            notify: Some(CharacteristicNotify {
                notify: true,
                method: CharacteristicNotifyMethod::Fun(Box::new(move |mut notifier| {
                    let state = to_browser.clone();
                    async move {
                        println!("[ble] a device is listening");
                        let mut frames = state.ble.subscribe();
                        tokio::spawn(async move {
                            loop {
                                tokio::select! {
                                    frame = frames.recv() => match frame {
                                        Ok(bytes) => if notifier.notify(bytes).await.is_err() {
                                            break;
                                        },
                                        Err(RecvError::Lagged(_)) => {}
                                        Err(RecvError::Closed) => break,
                                    },
                                    _ = notifier.stopped() => break,
                                }
                            }
                            println!("[ble] no device is listening any more");
                        });
                        let hello = state.router.lock().await.send_announce(now_secs());
                        dispatch_node_outbound(&state, hello).await;
                    }
                    .boxed()
                })),
                ..Default::default()
            }),
            ..Default::default()
        };

        let app = adapter
            .serve_gatt_application(Application {
                services: vec![Service {
                    uuid: uuid(SERVICE_UUID),
                    primary: true,
                    characteristics: vec![write, notify],
                    ..Default::default()
                }],
                ..Default::default()
            })
            .await?;
        let adv = adapter
            .advertise(Advertisement {
                service_uuids: [uuid(SERVICE_UUID)].into(),
                discoverable: Some(true),
                local_name: Some(format!("samvadam-{nick}")),
                ..Default::default()
            })
            .await?;

        state
            .router
            .lock()
            .await
            .set_transport_available(TransportKind::Bluetooth, true);
        Ok(BleServer {
            _session: session,
            _app: app,
            _adv: adv,
        })
    }
}

#[cfg(all(feature = "ble", target_os = "linux"))]
pub async fn start(state: Arc<RelayState>, nick: &str) -> Option<server::BleServer> {
    match server::start(state, nick).await {
        Ok(server) => {
            println!("[ble] ready: press \"Pair BLE\" in the web app (service {SERVICE_UUID})");
            Some(server)
        }
        Err(e) => {
            println!("[ble] could not start Bluetooth: {e}");
            None
        }
    }
}

#[cfg(not(all(feature = "ble", target_os = "linux")))]
pub async fn start(_state: Arc<RelayState>, _nick: &str) -> Option<()> {
    println!("[ble] off. On Linux, build with `--features ble` to offer service {SERVICE_UUID}");
    None
}
