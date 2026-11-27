use samvadam_core::Identity;

#[cfg(target_arch = "wasm32")]
use samvadam_core::IdentitySnapshot;

#[cfg(target_arch = "wasm32")]
const IDENTITY_KEY: &str = "samvadam_identity_v1";

#[cfg(target_arch = "wasm32")]
pub fn load_or_create_identity() -> Identity {
    if let Some(window) = web_sys::window() {
        if let Ok(Some(storage)) = window.local_storage() {
            if let Ok(Some(raw)) = storage.get_item(IDENTITY_KEY) {
                if let Ok(snap) = serde_json::from_str::<IdentitySnapshot>(&raw) {
                    return Identity::from_snapshot(snap);
                }
            }
            let id = Identity::generate("anon-peer");
            save_identity(&id);
            return id;
        }
    }
    Identity::generate("anon-peer")
}

#[cfg(not(target_arch = "wasm32"))]
pub fn load_or_create_identity() -> Identity {
    Identity::generate("anon-peer")
}

#[cfg(target_arch = "wasm32")]
pub fn save_identity(identity: &Identity) {
    if let Some(window) = web_sys::window() {
        if let Ok(Some(storage)) = window.local_storage() {
            if let Ok(json) = serde_json::to_string(&identity.to_snapshot()) {
                let _ = storage.set_item(IDENTITY_KEY, &json);
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn save_identity(_identity: &Identity) {}

#[cfg(target_arch = "wasm32")]
pub fn wipe_storage() {
    if let Some(window) = web_sys::window() {
        if let Ok(Some(storage)) = window.local_storage() {
            let _ = storage.remove_item(IDENTITY_KEY);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn wipe_storage() {}
