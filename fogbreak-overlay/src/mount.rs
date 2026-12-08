//! Multi-mount `mount_canvas` runtime, shared `Rc<RefCell<VectorcraftApp>>`,
//! `SliceApp` panel views, and `WgpuSetup::Existing` GPU sharing for `fogbreak-vector`.
#![cfg(target_arch = "wasm32")]
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use eframe::egui_wgpu::{WgpuSetup, WgpuSetupExisting};
use fogbreak_craft_mount::{
    HitTestBox, HitTestResult, MountLifecycleState, MountOptions, MountRegistry, PanelSlice,
    ReadbackVerifiedReceipt, SliceApp, ViewportInputMap,
};
use fogbreak_craft_theme::{EmbeddedChrome, palette};
use js_sys::{Object, Promise, Reflect};
use serde_json::{Value, json};
use vectorcraft_engine::Session;
use vectorcraft_ui_egui::{ControlRequest, Inbox, Services, VectorcraftApp};
use wasm_bindgen::JsCast as _;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::future_to_promise;

use crate::host_bridge::{
    self, ENGINE_ID, IoQueue, LOADING_ID, dispatch_rpc, parse_params, set_primary_canvas, to_js,
};
use crate::theme::apply_palette;

thread_local! {
    static SHARED_WGPU: RefCell<Option<WgpuSetupExisting>> = const { RefCell::new(None) };
    static SHARED_STATE: RefCell<Option<Rc<RefCell<SharedVectorState>>>> = const { RefCell::new(None) };
}

struct SharedVectorState {
    app: Rc<RefCell<VectorcraftApp>>,
    control_tx: Sender<ControlRequest>,
    io_queue: IoQueue,
    registry: MountRegistry,
    runners: HashMap<String, eframe::WebRunner>,
    contexts: HashMap<String, egui::Context>,
    slices: HashMap<String, PanelSlice>,
    primary_handle_id: Option<String>,
    host_installed: bool,
    dark: bool,
    embedded_chrome: bool,
}

impl SharedVectorState {
    fn ensure_initialized(dark: bool, embedded_chrome: bool) -> Rc<RefCell<Self>> {
        SHARED_STATE.with(|slot| {
            if let Some(existing) = slot.borrow().as_ref() {
                return existing.clone();
            }
            let page_inbox: Inbox = Arc::new(Mutex::new(Vec::new()));
            let io_queue = IoQueue::default();
            let (control_tx, control_rx) = std::sync::mpsc::channel();
            let session = Session::new();
            let services = Services {
                download: Some(Box::new(|name: &str, bytes: &[u8]| {
                    host_bridge::deliver_save(name, bytes)?;
                    Ok(())
                })),
                page_inbox: Some(page_inbox),
                ..Services::default()
            };
            let app = VectorcraftApp::new(session, services).with_control(control_rx);
            let state = Rc::new(RefCell::new(Self {
                app: Rc::new(RefCell::new(app)),
                control_tx,
                io_queue,
                registry: MountRegistry::default(),
                runners: HashMap::new(),
                contexts: HashMap::new(),
                slices: HashMap::new(),
                primary_handle_id: None,
                host_installed: false,
                dark,
                embedded_chrome,
            }));
            *slot.borrow_mut() = Some(state.clone());
            state
        })
    }

    fn drain_io(&self) {
        if let Ok(mut app) = self.app.try_borrow_mut() {
            self.io_queue.drain_into(&mut app);
        }
    }

    fn is_primary(&self, handle_id: &str) -> bool {
        self.primary_handle_id.as_deref() == Some(handle_id)
    }
}

fn query_string() -> String {
    web_sys::window()
        .and_then(|w| w.location().search().ok())
        .unwrap_or_default()
}

pub fn prefers_dark_default() -> bool {
    let q = query_string();
    if q.contains("theme=light") {
        return false;
    }
    if q.contains("theme=dark") {
        return true;
    }
    web_sys::window()
        .and_then(|w| w.match_media("(prefers-color-scheme: dark)").ok().flatten())
        .is_some_and(|m| m.matches())
}

#[derive(Clone, Debug)]
struct WebDisplay;

impl eframe::wgpu::rwh::HasDisplayHandle for WebDisplay {
    fn display_handle(
        &self,
    ) -> Result<eframe::wgpu::rwh::DisplayHandle<'_>, eframe::wgpu::rwh::HandleError> {
        Ok(eframe::wgpu::rwh::DisplayHandle::web())
    }
}

async fn ensure_wgpu_existing(
    canvas: &web_sys::HtmlCanvasElement,
    prefer_webgl: bool,
) -> Result<WgpuSetupExisting, String> {
    if let Some(existing) = SHARED_WGPU.with(|slot| slot.borrow().clone()) {
        return Ok(existing);
    }
    let backends = if prefer_webgl {
        eframe::wgpu::Backends::GL
    } else {
        eframe::wgpu::Backends::BROWSER_WEBGPU | eframe::wgpu::Backends::GL
    };
    let descriptor = eframe::wgpu::InstanceDescriptor {
        backends,
        display: Some(Box::new(WebDisplay)),
        ..eframe::wgpu::InstanceDescriptor::new_without_display_handle()
    };
    let instance = eframe::wgpu::util::new_instance_with_webgpu_detection(descriptor).await;
    let surface = instance
        .create_surface(eframe::wgpu::SurfaceTarget::Canvas(canvas.clone()))
        .map_err(|e| format!("wgpu create_surface failed: {e}"))?;
    let adapter = instance
        .request_adapter(&eframe::wgpu::RequestAdapterOptions {
            compatible_surface: Some(&surface),
            ..Default::default()
        })
        .await
        .map_err(|e| format!("wgpu request_adapter failed: {e}"))?;
    drop(surface);

    let limits = if adapter.get_info().backend == eframe::wgpu::Backend::Gl {
        eframe::wgpu::Limits::downlevel_webgl2_defaults().or_worse_values_from(&adapter.limits())
    } else {
        eframe::wgpu::Limits::default().or_worse_values_from(&adapter.limits())
    };
    let (device, queue) = adapter
        .request_device(&eframe::wgpu::DeviceDescriptor {
            label: Some("fogbreak-vector-shared"),
            required_limits: limits,
            ..Default::default()
        })
        .await
        .map_err(|e| format!("wgpu request_device failed: {e}"))?;

    let existing = WgpuSetupExisting {
        instance,
        adapter,
        device,
        queue,
    };
    SHARED_WGPU.with(|slot| *slot.borrow_mut() = Some(existing.clone()));
    Ok(existing)
}

struct VectorSliceShell {
    handle_id: String,
    shared: Rc<RefCell<SharedVectorState>>,
    panel_slice: PanelSlice,
    embedded_chrome: bool,
    dark: bool,
    slice_fonts_installed: bool,
}

impl SliceApp for VectorSliceShell {
    fn engine_id(&self) -> &'static str {
        ENGINE_ID
    }

    fn panel_slice(&self) -> PanelSlice {
        self.panel_slice
    }

    fn set_panel_slice(&mut self, slice: PanelSlice) {
        self.panel_slice = slice;
    }

    fn embedded_chrome(&self) -> bool {
        self.embedded_chrome
    }

    fn set_embedded_chrome(&mut self, embedded: bool) {
        self.embedded_chrome = embedded;
    }

    fn hit_test(&self, query: &HitTestBox) -> HitTestResult {
        let Ok(st) = self.shared.try_borrow() else {
            return HitTestResult {
                engine_id: ENGINE_ID.to_string(),
                panel_slice: self.panel_slice,
                bbox_norm: [query.x, query.y, query.width, query.height],
                hits: Vec::new(),
            };
        };
        let Ok(app) = st.app.try_borrow() else {
            return HitTestResult {
                engine_id: ENGINE_ID.to_string(),
                panel_slice: self.panel_slice,
                bbox_norm: [query.x, query.y, query.width, query.height],
                hits: Vec::new(),
            };
        };
        host_bridge::hit_test_document(&app, query, self.panel_slice)
    }

    fn readback_receipt(&self, verb: &str) -> ReadbackVerifiedReceipt {
        let Ok(st) = self.shared.try_borrow() else {
            return ReadbackVerifiedReceipt {
                verb: verb.to_string(),
                engine_id: ENGINE_ID.to_string(),
                verified: false,
                failing_invariants: vec!["state.borrow_available".to_string()],
                revision: 0,
                checksum_sha256: None,
            };
        };
        let Ok(app) = st.app.try_borrow() else {
            return ReadbackVerifiedReceipt {
                verb: verb.to_string(),
                engine_id: ENGINE_ID.to_string(),
                verified: false,
                failing_invariants: vec!["app.borrow_available".to_string()],
                revision: 0,
                checksum_sha256: None,
            };
        };
        host_bridge::build_readback_receipt(&app, verb)
    }
}

fn map_raw_input(raw: &mut egui::RawInput, input_map: &ViewportInputMap) {
    for ev in &mut raw.events {
        match ev {
            egui::Event::PointerMoved(pos) => {
                let (nx, ny) = input_map.map_pointer(pos.x, pos.y);
                *pos = egui::pos2(nx, ny);
            }
            egui::Event::PointerButton { pos, .. } => {
                let (nx, ny) = input_map.map_pointer(pos.x, pos.y);
                *pos = egui::pos2(nx, ny);
            }
            _ => {}
        }
    }
}

fn has_pointer_press(raw: &egui::RawInput) -> bool {
    raw.events
        .iter()
        .any(|ev| matches!(ev, egui::Event::PointerButton { pressed: true, .. }))
}

impl VectorSliceShell {
    fn sync_slice_from_registry(&mut self) -> bool {
        let Ok(st) = self.shared.try_borrow() else {
            return false;
        };
        if let Some(rec) = st.registry.get(&self.handle_id) {
            self.panel_slice = rec.panel_slice;
            self.embedded_chrome = rec.embedded_chrome;
            return rec.state == MountLifecycleState::Mounted;
        }
        false
    }

    fn draw_slice_panel(&mut self, ui: &mut egui::Ui, app: &mut VectorcraftApp) {
        let p = palette(self.dark);
        let fill = egui::Color32::from_rgb(p.background[0], p.background[1], p.background[2]);
        let frame = egui::Frame::NONE
            .fill(fill)
            .inner_margin(egui::Margin::same(6));
        match self.panel_slice {
            PanelSlice::Layers => {
                egui::CentralPanel::default().frame(frame).show(ui, |ui| {
                    vectorcraft_ui_egui::panels::layers::show(app, ui);
                });
            }
            PanelSlice::Outliner => {
                egui::CentralPanel::default().frame(frame).show(ui, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        vectorcraft_ui_egui::panels::artboards::show(app, ui);
                        ui.separator();
                        vectorcraft_ui_egui::panels::layers::show(app, ui);
                    });
                });
            }
            PanelSlice::Inspector => {
                egui::CentralPanel::default().frame(frame).show(ui, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        vectorcraft_ui_egui::panels::properties::show(app, ui);
                    });
                });
            }
            PanelSlice::Toolbar => {
                egui::CentralPanel::default().frame(frame).show(ui, |ui| {
                    vectorcraft_ui_egui::toolbar::show(app, ui);
                });
            }
            PanelSlice::Viewport => {
                let prev = app.ui.screen_mode;
                app.ui.screen_mode = 3;
                app.ui(ui);
                app.ui.screen_mode = prev;
            }
            _ => {
                let chrome = if self.embedded_chrome {
                    EmbeddedChrome::embedded()
                } else {
                    EmbeddedChrome::standalone()
                };
                if chrome.suppress_native_menus() && app.ui.screen_mode < 2 {
                    app.ui.screen_mode = 2;
                }
                app.ui(ui);
            }
        }
    }
}

impl eframe::App for VectorSliceShell {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let pressed = has_pointer_press(raw);
        let Ok(mut st) = self.shared.try_borrow_mut() else {
            return;
        };
        if pressed {
            st.registry.focus_viewport(&self.handle_id);
        }
        let Some(rec) = st.registry.get(&self.handle_id).cloned() else {
            return;
        };
        if rec.state != MountLifecycleState::Mounted {
            raw.events.clear();
            return;
        }
        map_raw_input(raw, &rec.input_map);
        if self.panel_slice == PanelSlice::Full || self.panel_slice == PanelSlice::Viewport {
            if let Ok(mut app) = st.app.try_borrow_mut() {
                app.raw_input_hook(ctx, raw);
            }
        }
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.sync_slice_from_registry() {
            return;
        }
        let Ok(st) = self.shared.try_borrow() else {
            return;
        };
        st.drain_io();
        let is_primary = st.is_primary(&self.handle_id);
        if let Ok(mut app) = st.app.try_borrow_mut() {
            if is_primary {
                app.tick(ctx);
                app.finish_ime_logic(ctx);
                let dirty = app.session.active().is_some_and(|d| d.is_dirty());
                host_bridge::emit_dirty(dirty);
            }
        }
        apply_palette(ctx, self.dark);
    }

    fn persist_egui_memory(&self) -> bool {
        false
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if !self.sync_slice_from_registry() {
            return;
        }
        let ctx = ui.ctx().clone();
        if !self.slice_fonts_installed
            && !matches!(self.panel_slice, PanelSlice::Full | PanelSlice::Viewport)
        {
            let b = if self.dark {
                vectorcraft_ui_egui::theme::Brightness::Dark
            } else {
                vectorcraft_ui_egui::theme::Brightness::Light
            };
            vectorcraft_ui_egui::theme::apply(&ctx, b);
            ctx.set_fonts(vectorcraft_ui_egui::theme::interface_fonts());
            self.slice_fonts_installed = true;
        }
        apply_palette(&ctx, self.dark);
        let app_rc = {
            let Ok(st) = self.shared.try_borrow() else {
                return;
            };
            st.app.clone()
        };
        let Ok(mut app) = app_rc.try_borrow_mut() else {
            return;
        };
        self.draw_slice_panel(ui, &mut app);
    }
}

async fn start_runner_on_canvas(
    shared: Rc<RefCell<SharedVectorState>>,
    handle_id: String,
    canvas: web_sys::HtmlCanvasElement,
    mount_opts: MountOptions,
) -> Result<(), String> {
    let prefer_webgl = query_string().contains("webgl");
    let existing_gpu = ensure_wgpu_existing(&canvas, prefer_webgl).await?;
    let mut options = eframe::WebOptions::default();
    options.wgpu_options.wgpu_setup = WgpuSetup::Existing(existing_gpu);

    let runner = eframe::WebRunner::new();
    {
        let mut st = shared.borrow_mut();
        st.runners.insert(handle_id.clone(), runner.clone());
    }

    let shared_for_cb = shared.clone();
    let hid_for_cb = handle_id.clone();
    let canvas_for_cb = canvas.clone();
    let slice = mount_opts.panel_slice;
    let embedded = mount_opts.embedded_chrome;
    let dark = mount_opts.dark;

    let result = runner
        .start(
            canvas.clone(),
            options,
            Box::new(move |cc| {
                let mut st = shared_for_cb.borrow_mut();
                st.contexts.insert(hid_for_cb.clone(), cc.egui_ctx.clone());
                if !st.host_installed {
                    let capabilities: Vec<String> = {
                        let app = st.app.borrow();
                        app.session
                            .commands()
                            .into_iter()
                            .map(|c| c.id.to_string())
                            .collect()
                    };
                    let inbox = st.app.borrow().services.page_inbox.clone();
                    if let Some(inbox) = inbox {
                        host_bridge::install_rpc_with_sender(
                            st.control_tx.clone(),
                            cc.egui_ctx.clone(),
                            inbox.clone(),
                            st.io_queue.clone(),
                            capabilities.clone(),
                        );
                        host_bridge::listen_open(&canvas_for_cb, inbox, cc.egui_ctx.clone());
                    }
                    set_primary_canvas(&canvas_for_cb);
                    host_bridge::emit_ready(&capabilities);
                    st.host_installed = true;
                }
                apply_palette(&cc.egui_ctx, dark);
                Ok(Box::new(VectorSliceShell {
                    handle_id: hid_for_cb,
                    shared: shared_for_cb.clone(),
                    panel_slice: slice,
                    embedded_chrome: embedded,
                    dark,
                    slice_fonts_installed: false,
                }))
            }),
        )
        .await;

    if let Some(document) = web_sys::window().and_then(|w| w.document())
        && let Some(el) = document.get_element_by_id(LOADING_ID)
    {
        match &result {
            Ok(()) => el.remove(),
            Err(e) => {
                el.set_inner_html(&format!("<p>Fogbreak Vector Studio failed to start: {e:?}</p>"))
            }
        }
    }

    result.map_err(|e| format!("WebRunner start failed: {e:?}"))
}

fn build_mount_handle_js(
    shared: Rc<RefCell<SharedVectorState>>,
    handle_id: String,
    initial_slice: PanelSlice,
) -> Object {
    let handle = Object::new();
    let _ = Reflect::set(&handle, &"handleId".into(), &JsValue::from_str(&handle_id));
    let _ = Reflect::set(&handle, &"engineId".into(), &JsValue::from_str(ENGINE_ID));
    let _ = Reflect::set(
        &handle,
        &"panelSlice".into(),
        &JsValue::from_str(initial_slice.as_str()),
    );
    let _ = Reflect::set(&handle, &"state".into(), &JsValue::from_str("mounted"));

    attach_lifecycle_methods(&handle, &shared, &handle_id);
    attach_rpc_methods(&handle, &shared, &handle_id);
    handle
}

fn attach_lifecycle_methods(
    handle: &Object,
    shared: &Rc<RefCell<SharedVectorState>>,
    handle_id: &str,
) {
    let sh = shared.clone();
    let hid = handle_id.to_string();
    let h_park = handle.clone();
    let park_fn = Closure::<dyn Fn() -> Promise>::new(move || {
        let sh = sh.clone();
        let hid = hid.clone();
        let h_obj = h_park.clone();
        future_to_promise(async move {
            let runner = {
                let mut st = sh.borrow_mut();
                st.registry.park(&hid);
                st.runners.remove(&hid)
            };
            if let Some(r) = runner {
                r.destroy();
            }
            let _ = Reflect::set(&h_obj, &"state".into(), &JsValue::from_str("parked"));
            Ok(JsValue::UNDEFINED)
        })
    });
    let _ = Reflect::set(handle, &"park".into(), park_fn.as_ref().unchecked_ref());
    park_fn.forget();

    let sh = shared.clone();
    let hid = handle_id.to_string();
    let h_res = handle.clone();
    let resume_fn = Closure::<dyn Fn(JsValue) -> Promise>::new(move |canvas_val: JsValue| {
        let sh = sh.clone();
        let hid = hid.clone();
        let h_obj = h_res.clone();
        future_to_promise(async move {
            let canvas = canvas_val
                .dyn_into::<web_sys::HtmlCanvasElement>()
                .map_err(|_| JsValue::from_str("resume requires an HTMLCanvasElement"))?;
            let opts = {
                let mut st = sh.borrow_mut();
                st.registry.resume(&hid);
                let rec = st.registry.get(&hid).cloned();
                MountOptions {
                    engine_id: ENGINE_ID.to_string(),
                    panel_slice: rec.as_ref().map_or(PanelSlice::Full, |r| r.panel_slice),
                    embedded_chrome: rec.as_ref().is_none_or(|r| r.embedded_chrome),
                    dark: st.dark,
                    device_pixel_ratio: rec.as_ref().map_or(1.0, |r| r.input_map.dpr),
                    viewport_id: rec
                        .as_ref()
                        .map_or_else(|| hid.clone(), |r| r.input_map.viewport_id.clone()),
                    ..MountOptions::default()
                }
            };
            start_runner_on_canvas(sh, hid, canvas, opts)
                .await
                .map_err(|e| JsValue::from_str(&e))?;
            let _ = Reflect::set(&h_obj, &"state".into(), &JsValue::from_str("mounted"));
            Ok(JsValue::UNDEFINED)
        })
    });
    let _ = Reflect::set(handle, &"resume".into(), resume_fn.as_ref().unchecked_ref());
    resume_fn.forget();

    let sh = shared.clone();
    let hid = handle_id.to_string();
    let resize_fn = Closure::<dyn Fn(f32, f32, JsValue)>::new(move |w: f32, h: f32, dpr_val: JsValue| {
        let dpr = dpr_val.as_f64().unwrap_or(1.0) as f32;
        if let Ok(mut st) = sh.try_borrow_mut() {
            st.registry.resize(&hid, w, h, dpr);
            if let Some(ctx) = st.contexts.get(&hid) {
                ctx.request_repaint();
            }
        }
    });
    let _ = Reflect::set(handle, &"resize".into(), resize_fn.as_ref().unchecked_ref());
    resize_fn.forget();

    let sh = shared.clone();
    let hid = handle_id.to_string();
    let h_slice = handle.clone();
    let slice_fn = Closure::<dyn Fn(String)>::new(move |slice_name: String| {
        if let Some(slice) = PanelSlice::parse(&slice_name)
            && let Ok(mut st) = sh.try_borrow_mut()
        {
            st.registry.set_panel_slice(&hid, slice);
            st.slices.insert(hid.clone(), slice);
            let _ = Reflect::set(
                &h_slice,
                &"panelSlice".into(),
                &JsValue::from_str(slice.as_str()),
            );
            if let Some(ctx) = st.contexts.get(&hid) {
                ctx.request_repaint();
            }
        }
    });
    let _ = Reflect::set(
        handle,
        &"setPanelSlice".into(),
        slice_fn.as_ref().unchecked_ref(),
    );
    slice_fn.forget();

    let sh = shared.clone();
    let hid = handle_id.to_string();
    let h_disp = handle.clone();
    let dispose_fn = Closure::<dyn Fn() -> Promise>::new(move || {
        let sh = sh.clone();
        let hid = hid.clone();
        let h_obj = h_disp.clone();
        future_to_promise(async move {
            let runner = {
                let mut st = sh.borrow_mut();
                st.registry.dispose(&hid);
                st.contexts.remove(&hid);
                st.slices.remove(&hid);
                if st.primary_handle_id.as_deref() == Some(hid.as_str()) {
                    st.primary_handle_id = st
                        .registry
                        .active_handles()
                        .first()
                        .map(|r| r.handle_id.clone());
                }
                st.runners.remove(&hid)
            };
            if let Some(r) = runner {
                r.destroy();
            }
            let _ = Reflect::set(&h_obj, &"state".into(), &JsValue::from_str("disposed"));
            Ok(JsValue::UNDEFINED)
        })
    });
    let _ = Reflect::set(handle, &"dispose".into(), dispose_fn.as_ref().unchecked_ref());
    dispose_fn.forget();
}

fn try_direct_rpc(
    sh: &Rc<RefCell<SharedVectorState>>,
    ctx: &egui::Context,
    slice: PanelSlice,
    method: &str,
    parsed: &Value,
) -> Option<Promise> {
    let st = sh.try_borrow().ok()?;
    match method {
        "beforeStop.readbackReceipt" => {
            let app = st.app.try_borrow().ok()?;
            let verb = parsed.get("verb").and_then(Value::as_str).unwrap_or("batch");
            let val = serde_json::to_value(host_bridge::build_readback_receipt(&app, verb))
                .unwrap_or(Value::Null);
            Some(future_to_promise(async move { Ok(to_js(&val)) }))
        }
        "selection.hitTest" => {
            let app = st.app.try_borrow().ok()?;
            let q = host_bridge::parse_hit_test_box(parsed, slice);
            let val = serde_json::to_value(host_bridge::hit_test_document(&app, &q, slice))
                .unwrap_or(Value::Null);
            Some(future_to_promise(async move { Ok(to_js(&val)) }))
        }
        "io.export" => {
            let app = st.app.try_borrow().ok()?;
            let res = host_bridge::export_rpc_payload(&app, parsed);
            Some(future_to_promise(async move {
                res.map(|v| to_js(&v)).map_err(|e| JsValue::from_str(&e))
            }))
        }
        "io.import" => {
            let mut app = st.app.try_borrow_mut().ok()?;
            let res = host_bridge::import_rpc_payload(&mut app, parsed);
            ctx.request_repaint();
            Some(future_to_promise(async move {
                res.map(|v| to_js(&v)).map_err(|e| JsValue::from_str(&e))
            }))
        }
        _ => None,
    }
}

fn attach_rpc_methods(
    handle: &Object,
    shared: &Rc<RefCell<SharedVectorState>>,
    handle_id: &str,
) {
    let sh = shared.clone();
    let hid = handle_id.to_string();
    let exec_fn = Closure::<dyn Fn(String, JsValue) -> Promise>::new(
        move |command: String, params: JsValue| {
            let (tx, io_q, ctx, slice) = {
                let st = sh.borrow();
                let ctx = st
                    .contexts
                    .get(&hid)
                    .cloned()
                    .or_else(|| st.contexts.values().next().cloned());
                let slice = st.slices.get(&hid).copied().unwrap_or(PanelSlice::Full);
                (st.control_tx.clone(), st.io_queue.clone(), ctx, slice)
            };
            let Some(ctx) = ctx else {
                return future_to_promise(async move {
                    Err(JsValue::from_str("Fogbreak Vector context unavailable"))
                });
            };
            let body = json!({ "command": command, "params": parse_params(&params) });
            dispatch_rpc(tx, io_q, ctx, "engine.execute".to_string(), body, slice)
        },
    );
    let _ = Reflect::set(handle, &"execute".into(), exec_fn.as_ref().unchecked_ref());
    exec_fn.forget();

    let sh = shared.clone();
    let hid = handle_id.to_string();
    let rpc_fn = Closure::<dyn Fn(String, JsValue) -> Promise>::new(
        move |method: String, params: JsValue| {
            let parsed = parse_params(&params);
            let (tx, io_q, ctx, slice) = {
                let st = sh.borrow();
                let ctx = st
                    .contexts
                    .get(&hid)
                    .cloned()
                    .or_else(|| st.contexts.values().next().cloned());
                let slice = st.slices.get(&hid).copied().unwrap_or(PanelSlice::Full);
                (st.control_tx.clone(), st.io_queue.clone(), ctx, slice)
            };
            let Some(ctx) = ctx else {
                return future_to_promise(async move {
                    Err(JsValue::from_str("Fogbreak Vector context unavailable"))
                });
            };
            if let Some(promise) = try_direct_rpc(&sh, &ctx, slice, &method, &parsed) {
                return promise;
            }
            dispatch_rpc(tx, io_q, ctx, method, parsed, slice)
        },
    );
    let _ = Reflect::set(handle, &"rpc".into(), rpc_fn.as_ref().unchecked_ref());
    rpc_fn.forget();
}

pub fn mount_canvas(canvas: web_sys::HtmlCanvasElement, opts: JsValue) -> Promise {
    let mut parsed = MountOptions::from_json(&parse_params(&opts));
    if parsed.engine_id.is_empty() {
        parsed.engine_id = ENGINE_ID.to_string();
    }
    if opts.is_undefined() || opts.is_null() {
        parsed.dark = prefers_dark_default();
    }

    future_to_promise(async move {
        if canvas.tag_name().eq_ignore_ascii_case("IFRAME") {
            return Err(JsValue::from_str(
                "Refusing to mount on an <iframe>; use <canvas data-host=\"page\">.",
            ));
        }
        let shared =
            SharedVectorState::ensure_initialized(parsed.dark, parsed.embedded_chrome);
        let record = {
            let mut st = shared.borrow_mut();
            let rec = st.registry.mount(&parsed);
            if st.primary_handle_id.is_none() || rec.panel_slice == PanelSlice::Full {
                st.primary_handle_id = Some(rec.handle_id.clone());
            }
            st.slices.insert(rec.handle_id.clone(), rec.panel_slice);
            rec
        };
        let _ = canvas.set_attribute("data-host", "page");
        let _ = canvas.set_attribute("data-engine", ENGINE_ID);
        let _ = canvas.set_attribute("data-mount-handle", &record.handle_id);
        let _ = canvas.set_attribute("data-panel-slice", record.panel_slice.as_str());
        let _ = canvas.set_attribute(
            "data-embedded-chrome",
            if record.embedded_chrome { "true" } else { "false" },
        );

        start_runner_on_canvas(shared.clone(), record.handle_id.clone(), canvas, parsed)
            .await
            .map_err(|e| JsValue::from_str(&e))?;

        let handle = build_mount_handle_js(shared, record.handle_id, record.panel_slice);
        Ok(handle.into())
    })
}
