mod app;
mod js_bridge;
mod sdp_codec;
mod storage;

use app::App;

fn main() {
    #[cfg(target_arch = "wasm32")]
    {
        console_error_panic_hook::set_once();
        leptos::prelude::mount_to_body(App);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = App;
        println!("samvadam-web is a WASM frontend; build with `trunk build --release`");
    }
}
