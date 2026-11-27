pub const SAMVADAM_BLE_SERVICE_UUID: &str = "7b5a0001-9e1c-4f8b-9a2d-4c8e1b0d0001";
#[allow(dead_code)]
pub const SAMVADAM_BLE_TX_CHAR_UUID: &str = "7b5a0001-9e1c-4f8b-9a2d-4c8e1b0d0002";
#[allow(dead_code)]
pub const SAMVADAM_BLE_RX_CHAR_UUID: &str = "7b5a0001-9e1c-4f8b-9a2d-4c8e1b0d0003";

#[cfg(feature = "ble")]
pub async fn start_ble_scanner() -> Result<(), String> {
    use btleplug::api::{Central, Manager as _, ScanFilter};
    use btleplug::platform::Manager;

    let manager = Manager::new().await.map_err(|e| e.to_string())?;
    let adapters = manager.adapters().await.map_err(|e| e.to_string())?;
    let central = adapters
        .into_iter()
        .next()
        .ok_or_else(|| "no Bluetooth adapter found".to_string())?;
    central
        .start_scan(ScanFilter::default())
        .await
        .map_err(|e| e.to_string())?;
    println!("[ble] btleplug central scan active (service {SAMVADAM_BLE_SERVICE_UUID})");
    Ok(())
}

#[cfg(not(feature = "ble"))]
pub async fn start_ble_scanner() -> Result<(), String> {
    println!("[ble] built without `--features ble`; BLE GATT bridge disabled (service {SAMVADAM_BLE_SERVICE_UUID})");
    Ok(())
}
