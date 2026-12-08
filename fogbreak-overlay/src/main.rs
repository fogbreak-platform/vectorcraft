//! Fogbreak Vector Studio browser runner (`WgpuSetup::Existing`, multi-mount `mount_canvas`).
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]
#![forbid(unsafe_code)]

#[cfg(target_arch = "wasm32")]
mod host_bridge;
#[cfg(target_arch = "wasm32")]
mod mount;
#[cfg(target_arch = "wasm32")]
mod theme;

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn mount_canvas(canvas: web_sys::HtmlCanvasElement, opts: wasm_bindgen::JsValue) -> js_sys::Promise {
    mount::mount_canvas(canvas, opts)
}

#[cfg(target_arch = "wasm32")]
fn main() {
    eframe::WebLogger::init(log::LevelFilter::Info).ok();
    if let Some(canvas) = host_bridge::find_auto_mount_canvas() {
        let opts = js_sys::Object::new();
        let _ = js_sys::Reflect::set(&opts, &"panelSlice".into(), &wasm_bindgen::JsValue::from_str("full"));
        let _ = js_sys::Reflect::set(&opts, &"embeddedChrome".into(), &wasm_bindgen::JsValue::from_bool(false));
        let _ = js_sys::Reflect::set(
            &opts,
            &"dark".into(),
            &wasm_bindgen::JsValue::from_bool(mount::prefers_dark_default()),
        );
        let _ = mount::mount_canvas(canvas, opts.into());
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("fogbreak-vector runs in the browser via trunk build --release");
}
