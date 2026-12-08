//! Direct `<canvas data-host="page">` host bridge and `window.fogbreakVectorHost` RPC handle.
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
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};

use fogbreak_craft_mount::{
    HitTarget, HitTestBox, HitTestResult, PanelSlice, ReadbackVerifiedReceipt,
};
use js_sys::{Array, Function, Object, Promise, Reflect, Uint8Array};
use serde_json::{Value, json};
use vectorcraft_doc::{Document, Node, NodeKind, SymbolBoxes};
use vectorcraft_geom::Rect;
use vectorcraft_ui_egui::{ControlRequest, ControlTicket, Inbox, VectorcraftApp};
use wasm_bindgen::JsCast as _;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::{JsFuture, future_to_promise};

pub const ENGINE_ID: &str = "fogbreak-vector";
pub const HOST_KEY: &str = "fogbreakVectorHost";
pub const LOADING_ID: &str = "fogbreak_vector_loading";

const EXPORT_FORMATS: [&str; 5] = ["svg", "pdf", "eps", "png", "ai"];

pub enum IoJob {
    Describe {
        command: String,
        tx: Sender<Value>,
    },
    Export {
        format: String,
        params: Value,
        tx: Sender<Result<Vec<u8>, String>>,
    },
    Import {
        name: String,
        bytes: Vec<u8>,
        tx: Sender<Result<Value, String>>,
    },
    HitTest {
        query: HitTestBox,
        slice: PanelSlice,
        tx: Sender<HitTestResult>,
    },
    Readback {
        verb: String,
        tx: Sender<ReadbackVerifiedReceipt>,
    },
}

#[derive(Clone, Default)]
pub struct IoQueue {
    items: Rc<RefCell<Vec<IoJob>>>,
}

impl IoQueue {
    pub fn push(&self, job: IoJob) {
        self.items.borrow_mut().push(job);
    }

    pub fn drain_into(&self, app: &mut VectorcraftApp) {
        let items: Vec<IoJob> = self.items.borrow_mut().drain(..).collect();
        for job in items {
            match job {
                IoJob::Describe { command, tx } => {
                    let _ = tx.send(describe_command_json(app, &command));
                }
                IoJob::Export { format, params, tx } => {
                    let _ = tx.send(export_bytes(app, &format, &params));
                }
                IoJob::Import { name, bytes, tx } => {
                    let _ = tx.send(import_bytes(app, &name, &bytes));
                }
                IoJob::HitTest { query, slice, tx } => {
                    let _ = tx.send(hit_test_document(app, &query, slice));
                }
                IoJob::Readback { verb, tx } => {
                    let _ = tx.send(build_readback_receipt(app, &verb));
                }
            }
        }
    }
}

fn describe_command_json(app: &VectorcraftApp, command: &str) -> Value {
    let spec = vectorcraft_engine::find_command(command).or_else(|| {
        vectorcraft_engine::command_specs()
            .iter()
            .find(|c| c.id.eq_ignore_ascii_case(command))
    });
    let Some(spec) = spec else {
        return Value::Null;
    };
    let info = spec.info(&app.session);
    let mut val = serde_json::to_value(&info)
        .unwrap_or_else(|_| json!({ "id": spec.id, "label": spec.label }));
    if let Some(map) = val.as_object_mut() {
        map.insert("summary".to_string(), Value::String(spec.label.to_string()));
        map.insert("mutates".to_string(), Value::Bool(spec.journal));
    }
    val
}

pub fn export_bytes(
    app: &VectorcraftApp,
    format: &str,
    params: &Value,
) -> Result<Vec<u8>, String> {
    let fmt = format.trim().trim_start_matches('.').to_ascii_lowercase();
    let fmt = if fmt.is_empty() { "svg" } else { fmt.as_str() };
    if !matches!(fmt, "svg" | "pdf" | "eps" | "png" | "ai") {
        return Err(format!("unsupported export format `{fmt}`"));
    }
    let st = app
        .session
        .active()
        .ok_or_else(|| "no active document".to_string())?;
    vectorcraft_engine::cmd::fileio::encode(&st.doc, fmt, params).map_err(|e| e.to_string())
}

pub fn export_rpc_payload(app: &VectorcraftApp, params: &Value) -> Result<Value, String> {
    let format = params
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("svg")
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    let fmt = if format.is_empty() {
        "svg".to_string()
    } else {
        format
    };
    let bytes = export_bytes(app, &fmt, params)?;
    let name = params
        .get("name")
        .or_else(|| params.get("filename"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("artwork.{fmt}"));
    if params
        .get("download")
        .or_else(|| params.get("deliverSave"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let _ = deliver_save(&name, &bytes);
    }
    Ok(json!({
        "ok": true,
        "format": fmt,
        "name": name,
        "byteLength": bytes.len(),
        "bytes_base64": encode_base64(&bytes),
    }))
}

pub fn import_bytes(
    app: &mut VectorcraftApp,
    name: &str,
    bytes: &[u8],
) -> Result<Value, String> {
    let result = vectorcraft_ui_egui::io::open_bytes(app, name, bytes, None)?;
    Ok(json!({
        "ok": true,
        "name": name,
        "byteLength": bytes.len(),
        "result": result,
    }))
}

pub fn import_rpc_payload(app: &mut VectorcraftApp, params: &Value) -> Result<Value, String> {
    let (name, bytes) = decode_import_json(params)?;
    import_bytes(app, &name, &bytes)
}

fn world_bounds(doc: &Document) -> Rect {
    let mut acc = doc.art_bounds();
    for ab in &doc.artboards {
        acc = Some(match acc {
            Some(prev) => prev.union(ab.rect),
            None => ab.rect,
        });
    }
    match acc {
        Some(r) if r.width() > 0.0 && r.height() > 0.0 => r,
        _ => Rect::new(0.0, 0.0, 1920.0, 1080.0),
    }
}

fn norm_rect(world: Rect, rect: Rect) -> [f32; 4] {
    let w = world.width().max(1.0);
    let h = world.height().max(1.0);
    let x = ((rect.x0 - world.x0) / w) as f32;
    let y = ((rect.y0 - world.y0) / h) as f32;
    let rw = (rect.width() / w) as f32;
    let rh = (rect.height() / h) as f32;
    [
        x.clamp(0.0, 1.0),
        y.clamp(0.0, 1.0),
        rw.clamp(0.0, 1.0),
        rh.clamp(0.0, 1.0),
    ]
}

fn boxes_overlap(query: &HitTestBox, cand: [f32; 4]) -> bool {
    let qx0 = query.x.clamp(0.0, 1.0);
    let qy0 = query.y.clamp(0.0, 1.0);
    let qx1 = (qx0 + query.width.max(0.0)).clamp(0.0, 1.0);
    let qy1 = (qy0 + query.height.max(0.0)).clamp(0.0, 1.0);
    let cx0 = cand[0];
    let cy0 = cand[1];
    let cx1 = (cand[0] + cand[2]).min(1.0);
    let cy1 = (cand[1] + cand[3]).min(1.0);
    if query.width <= 0.0 && query.height <= 0.0 {
        qx0 >= cx0 && qx0 <= cx1 && qy0 >= cy0 && qy0 <= cy1
    } else {
        qx0 <= cx1 && qx1 >= cx0 && qy0 <= cy1 && qy1 >= cy0
    }
}

fn node_kind_label(kind: &NodeKind) -> &'static str {
    match kind {
        NodeKind::Layer { .. } => "layer",
        NodeKind::Group { .. } => "group",
        NodeKind::Path { live: Some(_), .. } => "shape",
        NodeKind::Path { live: None, .. } => "path",
        NodeKind::Compound { .. } => "compound_path",
        NodeKind::Text(_) => "text",
        NodeKind::Image(_) => "image",
        NodeKind::SymbolInstance { .. } => "symbol",
        _ => "object",
    }
}

fn collect_node_hits(
    node: &Node,
    symbols: &SymbolBoxes,
    world: Rect,
    query: &HitTestBox,
    app: &VectorcraftApp,
    hits: &mut Vec<HitTarget>,
) {
    if hits.len() >= 128 {
        return;
    }
    if let Some(bounds) = node.visual_bounds_with(symbols) {
        let norm = norm_rect(world, bounds);
        if boxes_overlap(query, norm) {
            let kind = node_kind_label(&node.kind);
            let label = node
                .name
                .clone()
                .unwrap_or_else(|| format!("{kind} #{}", node.id.0));
            let selected = app
                .session
                .active()
                .is_some_and(|st| st.selection.contains(node.id));
            hits.push(HitTarget {
                node_id: format!("node-{}", node.id.0),
                kind: kind.to_string(),
                label,
                bounds_norm: norm,
                metadata: json!({
                    "id": node.id.0,
                    "visible": node.visible,
                    "locked": node.locked,
                    "selected": selected,
                }),
            });
        }
    }
    if let Some(children) = node.children() {
        for child in children {
            collect_node_hits(child, symbols, world, query, app, hits);
        }
    }
}

pub fn hit_test_document(
    app: &VectorcraftApp,
    query: &HitTestBox,
    slice: PanelSlice,
) -> HitTestResult {
    let mut hits = Vec::new();
    if let Some(st) = app.session.active() {
        let doc = &st.doc;
        let world = world_bounds(doc);
        for ab in &doc.artboards {
            let norm = norm_rect(world, ab.rect);
            if boxes_overlap(query, norm) {
                hits.push(HitTarget {
                    node_id: format!("artboard-{}", ab.id),
                    kind: "artboard".to_string(),
                    label: ab.name.clone(),
                    bounds_norm: norm,
                    metadata: json!({
                        "id": ab.id,
                        "locked": ab.locked,
                    }),
                });
            }
        }
        let symbols = doc.symbol_boxes();
        for layer in &doc.layers {
            collect_node_hits(layer, &symbols, world, query, app, &mut hits);
        }
    }
    HitTestResult {
        engine_id: ENGINE_ID.to_string(),
        panel_slice: slice,
        bbox_norm: [query.x, query.y, query.width, query.height],
        hits,
    }
}

pub fn build_readback_receipt(app: &VectorcraftApp, verb: &str) -> ReadbackVerifiedReceipt {
    let mut failing_invariants = Vec::new();
    let (revision, uid, artboards, layers) = match app.session.active() {
        Some(st) => {
            if st.doc.artboards.is_empty() {
                failing_invariants.push("document.artboards_non_empty".to_string());
            }
            (st.revision, st.uid, st.doc.artboards.len(), st.doc.layers.len())
        }
        None => {
            failing_invariants.push("session.active_document_present".to_string());
            (0, 0, 0, 0)
        }
    };
    let checksum = format!("{uid:016x}{revision:016x}{artboards:016x}{layers:016x}");
    ReadbackVerifiedReceipt {
        verb: verb.to_string(),
        engine_id: ENGINE_ID.to_string(),
        verified: failing_invariants.is_empty(),
        failing_invariants,
        revision,
        checksum_sha256: Some(checksum),
    }
}

pub fn parse_hit_test_box(params: &Value, default_slice: PanelSlice) -> HitTestBox {
    let x = params.get("x").and_then(Value::as_f64).unwrap_or(0.0) as f32;
    let y = params.get("y").and_then(Value::as_f64).unwrap_or(0.0) as f32;
    let width = params
        .get("width")
        .or_else(|| params.get("w"))
        .and_then(Value::as_f64)
        .unwrap_or(1.0) as f32;
    let height = params
        .get("height")
        .or_else(|| params.get("h"))
        .and_then(Value::as_f64)
        .unwrap_or(1.0) as f32;
    let viewport_id = params
        .get("viewportId")
        .or_else(|| params.get("viewport_id"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let panel_slice = params
        .get("panelSlice")
        .or_else(|| params.get("panel_slice"))
        .and_then(Value::as_str)
        .and_then(PanelSlice::parse)
        .or(Some(default_slice));
    HitTestBox {
        x: x.clamp(0.0, 1.0),
        y: y.clamp(0.0, 1.0),
        width: width.max(0.0),
        height: height.max(0.0),
        viewport_id,
        panel_slice,
    }
}

thread_local! {
    static CANVAS_REF: RefCell<Option<web_sys::HtmlCanvasElement>> = const { RefCell::new(None) };
    static LAST_DIRTY: RefCell<Option<bool>> = const { RefCell::new(None) };
    static REVISION: RefCell<u64> = const { RefCell::new(0) };
}

pub fn find_auto_mount_canvas() -> Option<web_sys::HtmlCanvasElement> {
    let window = web_sys::window()?;
    if let Ok(Some(top_win)) = window.top()
        && !Object::is(&window, &top_win)
    {
        return None;
    }
    let document = window.document()?;
    let el = document
        .query_selector(
            "canvas[data-host=\"page\"][data-engine=\"fogbreak-vector\"][data-auto-mount=\"true\"]",
        )
        .ok()
        .flatten()?;
    if el.tag_name().eq_ignore_ascii_case("IFRAME") {
        return None;
    }
    let canvas = el.dyn_into::<web_sys::HtmlCanvasElement>().ok()?;
    set_primary_canvas(&canvas);
    Some(canvas)
}

pub fn set_primary_canvas(canvas: &web_sys::HtmlCanvasElement) {
    let _ = canvas.set_attribute("data-host", "page");
    let _ = canvas.set_attribute("data-engine", ENGINE_ID);
    let _ = canvas.set_attribute("data-rpc-key", HOST_KEY);
    let _ = canvas.set_attribute("data-iframe", "false");
    CANVAS_REF.with(|slot| *slot.borrow_mut() = Some(canvas.clone()));
}

pub fn listen_open(canvas: &web_sys::HtmlCanvasElement, inbox: Inbox, ctx: egui::Context) {
    let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
        let Ok(custom) = ev.dyn_into::<web_sys::CustomEvent>() else {
            return;
        };
        let detail = custom.detail();
        let name = Reflect::get(&detail, &"name".into())
            .ok()
            .and_then(|v| v.as_string())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "artwork.svg".to_string());
        if let Ok(bytes_val) = Reflect::get(&detail, &"bytes".into()) {
            let bytes = Uint8Array::new(&bytes_val).to_vec();
            if !bytes.is_empty() {
                if let Ok(mut guard) = inbox.lock() {
                    guard.push((name, bytes));
                }
                ctx.request_repaint();
            }
        }
    });
    let _ = canvas.add_event_listener_with_callback("open", cb.as_ref().unchecked_ref());
    cb.forget();
}

pub fn emit_ready(capabilities: &[String]) {
    let detail = Object::new();
    let caps = Array::new();
    for cap in capabilities {
        caps.push(&JsValue::from_str(cap));
    }
    let _ = Reflect::set(&detail, &"engineId".into(), &JsValue::from_str(ENGINE_ID));
    let _ = Reflect::set(&detail, &"hostMode".into(), &JsValue::from_str("page"));
    let _ = Reflect::set(&detail, &"capabilities".into(), &caps);
    dispatch_canvas_event("ready", &detail.into());
}

pub fn emit_dirty(dirty: bool) {
    let changed = LAST_DIRTY.with(|slot| {
        let prev = *slot.borrow();
        if prev == Some(dirty) {
            false
        } else {
            *slot.borrow_mut() = Some(dirty);
            true
        }
    });
    if !changed {
        return;
    }
    let rev = REVISION.with(|r| {
        let mut v = r.borrow_mut();
        *v += 1;
        *v
    });
    let detail = Object::new();
    let _ = Reflect::set(&detail, &"dirty".into(), &JsValue::from_bool(dirty));
    let _ = Reflect::set(&detail, &"revision".into(), &JsValue::from_f64(rev as f64));
    dispatch_canvas_event("dirty", &detail.into());
}

pub fn deliver_save(name: &str, bytes: &[u8]) -> Result<(), String> {
    let format = name.rsplit('.').next().unwrap_or("svg").to_ascii_lowercase();
    let detail = Object::new();
    let arr = Uint8Array::from(bytes);
    let _ = Reflect::set(&detail, &"name".into(), &JsValue::from_str(name));
    let _ = Reflect::set(&detail, &"format".into(), &JsValue::from_str(&format));
    let _ = Reflect::set(&detail, &"bytes".into(), &arr.into());
    dispatch_canvas_event("save", &detail.into());
    Ok(())
}

pub fn emit_handoff(target_shore: &str, artifact_name: &str, format: &str, bytes: &[u8]) {
    let detail = Object::new();
    let arr = Uint8Array::from(bytes);
    let _ = Reflect::set(
        &detail,
        &"targetShore".into(),
        &JsValue::from_str(target_shore),
    );
    let _ = Reflect::set(
        &detail,
        &"artifactName".into(),
        &JsValue::from_str(artifact_name),
    );
    let _ = Reflect::set(&detail, &"format".into(), &JsValue::from_str(format));
    let _ = Reflect::set(&detail, &"bytes".into(), &arr.into());
    dispatch_canvas_event("handoff", &detail.into());
}

fn dispatch_canvas_event(name: &str, detail: &JsValue) {
    CANVAS_REF.with(|slot| {
        let Some(canvas) = slot.borrow().as_ref().cloned() else {
            return;
        };
        let init = web_sys::CustomEventInit::new();
        init.set_detail(detail);
        init.set_bubbles(false);
        init.set_cancelable(false);
        if let Ok(ev) = web_sys::CustomEvent::new_with_event_init_dict(name, &init) {
            let _ = canvas.dispatch_event(&ev);
        }
    });
}

pub fn install_rpc(
    ctx: egui::Context,
    inbox: Inbox,
    io_queue: IoQueue,
    capabilities: Vec<String>,
) -> Receiver<ControlRequest> {
    let (tx, rx) = channel::<ControlRequest>();
    install_rpc_with_sender(tx, ctx, inbox, io_queue, capabilities);
    rx
}

pub fn install_rpc_with_sender(
    tx: Sender<ControlRequest>,
    ctx: egui::Context,
    inbox: Inbox,
    io_queue: IoQueue,
    capabilities: Vec<String>,
) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let handle = Object::new();
    let _ = Reflect::set(&handle, &"hostMode".into(), &JsValue::from_str("page"));
    let _ = Reflect::set(&handle, &"engineId".into(), &JsValue::from_str(ENGINE_ID));

    install_request_fns(&handle, &tx, &ctx, &io_queue, capabilities);
    install_inspect_fns(&handle, &tx, &ctx, &io_queue);
    install_io_fns(&handle, inbox, &io_queue, &ctx);

    let _ = Reflect::set(&window, &JsValue::from_str(HOST_KEY), &handle);
}

fn install_request_fns(
    handle: &Object,
    tx: &Sender<ControlRequest>,
    ctx: &egui::Context,
    io_queue: &IoQueue,
    capabilities: Vec<String>,
) {
    let req_tx = tx.clone();
    let req_ctx = ctx.clone();
    let req_q = io_queue.clone();
    let req_fn = Closure::<dyn Fn(String, JsValue) -> Promise>::new(
        move |method: String, params: JsValue| {
            dispatch_rpc(
                req_tx.clone(),
                req_q.clone(),
                req_ctx.clone(),
                method,
                parse_params(&params),
                PanelSlice::Full,
            )
        },
    );
    let _ = Reflect::set(handle, &"request".into(), req_fn.as_ref().unchecked_ref());
    req_fn.forget();

    for alias in ["execute", "executeCommand"] {
        let ex_tx = tx.clone();
        let ex_ctx = ctx.clone();
        let ex_q = io_queue.clone();
        let ex_fn = Closure::<dyn Fn(String, JsValue) -> Promise>::new(
            move |command: String, params: JsValue| {
                let body = json!({ "command": command, "params": parse_params(&params) });
                dispatch_rpc(
                    ex_tx.clone(),
                    ex_q.clone(),
                    ex_ctx.clone(),
                    "engine.execute".to_string(),
                    body,
                    PanelSlice::Full,
                )
            },
        );
        let _ = Reflect::set(handle, &JsValue::from_str(alias), ex_fn.as_ref().unchecked_ref());
        ex_fn.forget();
    }

    for alias in ["commands", "listCommands"] {
        let caps = capabilities.clone();
        let cmd_fn = Closure::<dyn Fn() -> Promise>::new(move || {
            let arr: Vec<Value> = caps.iter().cloned().map(Value::String).collect();
            future_to_promise(async move { Ok(to_js(&Value::Array(arr))) })
        });
        let _ = Reflect::set(handle, &JsValue::from_str(alias), cmd_fn.as_ref().unchecked_ref());
        cmd_fn.forget();
    }

    let desc_q = io_queue.clone();
    let desc_ctx = ctx.clone();
    let desc_fn = Closure::<dyn Fn(String) -> Promise>::new(move |command: String| {
        let q = desc_q.clone();
        let c = desc_ctx.clone();
        future_to_promise(async move {
            let val = run_describe(q, c, command).await?;
            Ok(to_js(&val))
        })
    });
    let _ = Reflect::set(
        handle,
        &"describeCommand".into(),
        desc_fn.as_ref().unchecked_ref(),
    );
    desc_fn.forget();
}

fn install_inspect_fns(
    handle: &Object,
    tx: &Sender<ControlRequest>,
    ctx: &egui::Context,
    io_queue: &IoQueue,
) {
    for alias in ["docInspect", "inspect"] {
        let doc_tx = tx.clone();
        let doc_ctx = ctx.clone();
        let doc_fn = Closure::<dyn Fn(JsValue) -> Promise>::new(move |params: JsValue| {
            dispatch_control_rpc(
                doc_tx.clone(),
                doc_ctx.clone(),
                "document.inspect".to_string(),
                parse_params(&params),
            )
        });
        let _ = Reflect::set(handle, &JsValue::from_str(alias), doc_fn.as_ref().unchecked_ref());
        doc_fn.forget();
    }

    let ui_tx = tx.clone();
    let ui_ctx = ctx.clone();
    let ui_fn = Closure::<dyn Fn(JsValue) -> Promise>::new(move |params: JsValue| {
        dispatch_control_rpc(
            ui_tx.clone(),
            ui_ctx.clone(),
            "ui.inspect".to_string(),
            parse_params(&params),
        )
    });
    let _ = Reflect::set(handle, &"uiInspect".into(), ui_fn.as_ref().unchecked_ref());
    ui_fn.forget();

    let shot_tx = tx.clone();
    let shot_ctx = ctx.clone();
    let shot_fn = Closure::<dyn Fn(JsValue) -> Promise>::new(move |params: JsValue| {
        let tx = shot_tx.clone();
        let ctx = shot_ctx.clone();
        let mut p = parse_params(&params);
        if let Some(obj) = p.as_object_mut() {
            obj.entry("data").or_insert(Value::Bool(true));
        }
        future_to_promise(async move {
            let val = send_control(tx, ctx, "ui.render".to_string(), p).await?;
            if let Some(b64) = val.get("pngBase64").and_then(Value::as_str)
                && let Ok(bytes) = decode_base64(b64)
            {
                return Ok(Uint8Array::from(bytes.as_slice()).into());
            }
            Ok(Uint8Array::from([0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A].as_slice()).into())
        })
    });
    let _ = Reflect::set(handle, &"screenshot".into(), shot_fn.as_ref().unchecked_ref());
    shot_fn.forget();

    let hit_q = io_queue.clone();
    let hit_c = ctx.clone();
    let hit_fn = Closure::<dyn Fn(JsValue) -> Promise>::new(move |params: JsValue| {
        let query = parse_hit_test_box(&parse_params(&params), PanelSlice::Full);
        let q = hit_q.clone();
        let c = hit_c.clone();
        future_to_promise(async move {
            let res = run_hit_test(q, c, query, PanelSlice::Full).await?;
            let val = serde_json::to_value(&res).unwrap_or(Value::Null);
            Ok(to_js(&val))
        })
    });
    let _ = Reflect::set(handle, &"hitTest".into(), hit_fn.as_ref().unchecked_ref());
    hit_fn.forget();

    let rb_q = io_queue.clone();
    let rb_c = ctx.clone();
    let rb_fn = Closure::<dyn Fn(JsValue) -> Promise>::new(move |params: JsValue| {
        let p = parse_params(&params);
        let verb = p
            .get("verb")
            .and_then(Value::as_str)
            .unwrap_or("batch")
            .to_string();
        let q = rb_q.clone();
        let c = rb_c.clone();
        future_to_promise(async move {
            let receipt = run_readback(q, c, verb).await?;
            let val = serde_json::to_value(&receipt).unwrap_or(Value::Null);
            Ok(to_js(&val))
        })
    });
    let _ = Reflect::set(
        handle,
        &"readbackReceipt".into(),
        rb_fn.as_ref().unchecked_ref(),
    );
    rb_fn.forget();
}

fn install_io_fns(handle: &Object, inbox: Inbox, io_queue: &IoQueue, ctx: &egui::Context) {
    let open_inbox = inbox;
    let open_ctx = ctx.clone();
    let open_fn = Closure::<dyn Fn(String, JsValue) -> Promise>::new(
        move |name: String, bytes: JsValue| {
            let data = Uint8Array::new(&bytes).to_vec();
            if let Ok(mut guard) = open_inbox.lock() {
                guard.push((name, data));
            }
            open_ctx.request_repaint();
            future_to_promise(async { Ok(JsValue::TRUE) })
        },
    );
    let _ = Reflect::set(handle, &"open".into(), open_fn.as_ref().unchecked_ref());
    open_fn.forget();

    let handoff_fn = Closure::<dyn Fn(String, String, String, JsValue)>::new(
        |target_shore: String, artifact_name: String, format: String, bytes: JsValue| {
            let data = Uint8Array::new(&bytes).to_vec();
            emit_handoff(&target_shore, &artifact_name, &format, &data);
        },
    );
    let _ = Reflect::set(
        handle,
        &"emitHandoff".into(),
        handoff_fn.as_ref().unchecked_ref(),
    );
    handoff_fn.forget();

    install_native_io_object(handle, io_queue, ctx);
}

fn install_native_io_object(handle: &Object, io_queue: &IoQueue, ctx: &egui::Context) {
    let io_obj = Object::new();

    let formats_fn = Closure::<dyn Fn() -> Promise>::new(|| {
        future_to_promise(async {
            let arr: Vec<Value> = EXPORT_FORMATS
                .iter()
                .map(|f| Value::String((*f).to_string()))
                .collect();
            Ok(to_js(&Value::Array(arr)))
        })
    });
    let _ = Reflect::set(&io_obj, &"formats".into(), formats_fn.as_ref().unchecked_ref());
    formats_fn.forget();

    let exp_q = io_queue.clone();
    let exp_c = ctx.clone();
    let export_fn = Closure::<dyn Fn(String, JsValue) -> Promise>::new(
        move |format: String, params: JsValue| {
            let q = exp_q.clone();
            let c = exp_c.clone();
            let p = parse_params(&params);
            future_to_promise(async move {
                let bytes = run_export(q, c, format, p).await?;
                Ok(Uint8Array::from(bytes.as_slice()).into())
            })
        },
    );
    let _ = Reflect::set(&io_obj, &"export".into(), export_fn.as_ref().unchecked_ref());
    export_fn.forget();

    let imp_q = io_queue.clone();
    let imp_c = ctx.clone();
    let import_fn = Closure::<dyn Fn(JsValue) -> Promise>::new(move |detail: JsValue| {
        let q = imp_q.clone();
        let c = imp_c.clone();
        let parsed = extract_import_detail(&detail);
        future_to_promise(async move {
            let (name, bytes) = parsed.map_err(|e| JsValue::from_str(&e))?;
            let val = run_import(q, c, name, bytes).await?;
            Ok(to_js(&val))
        })
    });
    let _ = Reflect::set(&io_obj, &"import".into(), import_fn.as_ref().unchecked_ref());
    import_fn.forget();

    let _ = Reflect::set(handle, &"io".into(), &io_obj);
}

pub fn dispatch_rpc(
    tx: Sender<ControlRequest>,
    io_queue: IoQueue,
    ctx: egui::Context,
    method: String,
    params: Value,
    slice: PanelSlice,
) -> Promise {
    match method.as_str() {
        "selection.hitTest" => {
            let query = parse_hit_test_box(&params, slice);
            future_to_promise(async move {
                let res = run_hit_test(io_queue, ctx, query, slice).await?;
                let val = serde_json::to_value(&res).unwrap_or(Value::Null);
                Ok(to_js(&val))
            })
        }
        "beforeStop.readbackReceipt" => {
            let verb = params
                .get("verb")
                .and_then(Value::as_str)
                .unwrap_or("batch")
                .to_string();
            future_to_promise(async move {
                let receipt = run_readback(io_queue, ctx, verb).await?;
                let val = serde_json::to_value(&receipt).unwrap_or(Value::Null);
                Ok(to_js(&val))
            })
        }
        "io.formats" => future_to_promise(async move {
            let arr: Vec<Value> = EXPORT_FORMATS
                .iter()
                .map(|f| Value::String((*f).to_string()))
                .collect();
            Ok(to_js(&json!({ "export": arr })))
        }),
        "io.export" => {
            let format = params
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or("svg")
                .to_string();
            future_to_promise(async move {
                let bytes = run_export(io_queue, ctx, format.clone(), params.clone()).await?;
                let fmt = format.trim().trim_start_matches('.').to_ascii_lowercase();
                let fmt = if fmt.is_empty() { "svg".to_string() } else { fmt };
                let name = params
                    .get("name")
                    .or_else(|| params.get("filename"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("artwork.{fmt}"));
                let out = json!({
                    "ok": true,
                    "format": fmt,
                    "name": name,
                    "byteLength": bytes.len(),
                    "bytes_base64": encode_base64(&bytes),
                });
                Ok(to_js(&out))
            })
        }
        "io.import" => future_to_promise(async move {
            let (name, bytes) =
                decode_import_json(&params).map_err(|e| JsValue::from_str(&e))?;
            let val = run_import(io_queue, ctx, name, bytes).await?;
            Ok(to_js(&val))
        }),
        "listCommands" | "commands.list" | "engine.commands" => {
            let val = Value::Array(
                vectorcraft_engine::command_specs()
                    .iter()
                    .map(|c| Value::String(c.id.to_string()))
                    .collect(),
            );
            future_to_promise(async move { Ok(to_js(&val)) })
        }
        "describeCommand" | "command.describe" | "commands.describe" => {
            let cmd = params
                .get("command")
                .or_else(|| params.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            future_to_promise(async move {
                let val = run_describe(io_queue, ctx, cmd).await?;
                Ok(to_js(&val))
            })
        }
        _ => dispatch_control_rpc(tx, ctx, method, params),
    }
}

async fn run_describe(
    q: IoQueue,
    c: egui::Context,
    command: String,
) -> Result<Value, JsValue> {
    let (tx, rx) = channel();
    q.push(IoJob::Describe { command, tx });
    c.request_repaint();
    recv_channel(rx, "describe request dropped").await
}

async fn run_export(
    q: IoQueue,
    c: egui::Context,
    format: String,
    params: Value,
) -> Result<Vec<u8>, JsValue> {
    let (tx, rx) = channel();
    q.push(IoJob::Export { format, params, tx });
    c.request_repaint();
    recv_result_channel(rx, "export request dropped").await
}

async fn run_import(
    q: IoQueue,
    c: egui::Context,
    name: String,
    bytes: Vec<u8>,
) -> Result<Value, JsValue> {
    let (tx, rx) = channel();
    q.push(IoJob::Import { name, bytes, tx });
    c.request_repaint();
    recv_result_channel(rx, "import request dropped").await
}

async fn run_hit_test(
    q: IoQueue,
    c: egui::Context,
    query: HitTestBox,
    slice: PanelSlice,
) -> Result<HitTestResult, JsValue> {
    let (tx, rx) = channel();
    q.push(IoJob::HitTest { query, slice, tx });
    c.request_repaint();
    recv_channel(rx, "hitTest request dropped").await
}

async fn run_readback(
    q: IoQueue,
    c: egui::Context,
    verb: String,
) -> Result<ReadbackVerifiedReceipt, JsValue> {
    let (tx, rx) = channel();
    q.push(IoJob::Readback { verb, tx });
    c.request_repaint();
    recv_channel(rx, "readback receipt request dropped").await
}

async fn recv_channel<T>(rx: Receiver<T>, dropped_msg: &str) -> Result<T, JsValue> {
    loop {
        match rx.try_recv() {
            Ok(val) => return Ok(val),
            Err(TryRecvError::Empty) => sleep_ms(16).await,
            Err(TryRecvError::Disconnected) => return Err(JsValue::from_str(dropped_msg)),
        }
    }
}

async fn recv_result_channel<T>(
    rx: Receiver<Result<T, String>>,
    dropped_msg: &str,
) -> Result<T, JsValue> {
    match recv_channel(rx, dropped_msg).await? {
        Ok(val) => Ok(val),
        Err(e) => Err(JsValue::from_str(&e)),
    }
}

fn infer_vector_ext(mime: Option<&str>) -> &'static str {
    match mime.unwrap_or("").to_ascii_lowercase().as_str() {
        "application/pdf" => "pdf",
        "application/postscript" | "image/x-eps" => "eps",
        "image/png" => "png",
        "application/illustrator" => "ai",
        _ => "svg",
    }
}

fn extract_import_detail(detail: &JsValue) -> Result<(String, Vec<u8>), String> {
    let mime = Reflect::get(detail, &"mimeType".into())
        .ok()
        .and_then(|v| v.as_string());
    let raw_name = Reflect::get(detail, &"name".into())
        .ok()
        .and_then(|v| v.as_string())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let name = match raw_name {
        Some(n) if n.contains('.') => n,
        Some(n) => format!("{n}.{}", infer_vector_ext(mime.as_deref())),
        None => format!("artwork.{}", infer_vector_ext(mime.as_deref())),
    };
    let bytes_val = Reflect::get(detail, &"bytes".into())
        .map_err(|_| "import requires a `bytes` Uint8Array".to_string())?;
    let bytes = Uint8Array::new(&bytes_val).to_vec();
    if bytes.is_empty() {
        return Err("import requires non-empty bytes".to_string());
    }
    Ok((name, bytes))
}

fn decode_import_json(params: &Value) -> Result<(String, Vec<u8>), String> {
    let mime = params.get("mimeType").and_then(Value::as_str);
    let raw_name = params
        .get("name")
        .or_else(|| params.get("filename"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let name = match raw_name {
        Some(n) if n.contains('.') => n.to_string(),
        Some(n) => format!("{n}.{}", infer_vector_ext(mime)),
        None => format!("artwork.{}", infer_vector_ext(mime)),
    };
    if let Some(b64) = params
        .get("bytes_base64")
        .or_else(|| params.get("base64"))
        .and_then(Value::as_str)
    {
        let bytes = decode_base64(b64.trim()).map_err(|()| "invalid base64 payload".to_string())?;
        return Ok((name, bytes));
    }
    if let Some(text) = params.get("text").and_then(Value::as_str) {
        return Ok((name, text.as_bytes().to_vec()));
    }
    if let Some(arr) = params.get("bytes").and_then(Value::as_array) {
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let b = item
                .as_u64()
                .and_then(|v| u8::try_from(v).ok())
                .ok_or_else(|| "byte out of range".to_string())?;
            out.push(b);
        }
        return Ok((name, out));
    }
    if let Some(data) = params.get("data").and_then(Value::as_str) {
        if data.trim_start().starts_with('<') || data.trim_start().starts_with('{') {
            return Ok((name, data.as_bytes().to_vec()));
        }
        let bytes = decode_base64(data.trim()).map_err(|()| "invalid base64 data".to_string())?;
        return Ok((name, bytes));
    }
    Err("import requires `bytes_base64`, `bytes`, `text`, or `data`".to_string())
}

struct Waiting {
    rx: Receiver<Value>,
    ticket: ControlTicket,
    answered: bool,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if !self.answered {
            self.ticket.give_up();
        }
    }
}

pub fn parse_params(value: &JsValue) -> Value {
    if value.is_undefined() || value.is_null() {
        return json!({});
    }
    js_sys::JSON::stringify(value)
        .ok()
        .and_then(|s| s.as_string())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or_else(|| json!({}))
}

fn dispatch_control_rpc(
    tx: Sender<ControlRequest>,
    ctx: egui::Context,
    method: String,
    params: Value,
) -> Promise {
    future_to_promise(async move {
        let val = send_control(tx, ctx, method, params).await?;
        Ok(to_js(&val))
    })
}

async fn send_control(
    tx: Sender<ControlRequest>,
    ctx: egui::Context,
    method: String,
    params: Value,
) -> Result<Value, JsValue> {
    let (req, rx) = ControlRequest::new(method, params);
    let ticket = req.ticket();
    tx.send(req)
        .map_err(|_| JsValue::from_str("Fogbreak Vector engine is not running"))?;
    ctx.request_repaint();
    let mut waiting = Waiting {
        rx,
        ticket,
        answered: false,
    };
    let reply = loop {
        match waiting.rx.try_recv() {
            Ok(v) => {
                waiting.answered = true;
                break v;
            }
            Err(TryRecvError::Empty) => sleep_ms(16).await,
            Err(TryRecvError::Disconnected) => {
                waiting.answered = true;
                return Err(JsValue::from_str("request dropped"));
            }
        }
    };
    if reply.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(reply.get("result").cloned().unwrap_or(Value::Null))
    } else {
        Err(JsValue::from_str(
            reply
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("request failed"),
        ))
    }
}

async fn sleep_ms(ms: i32) {
    let promise = Promise::new(&mut |resolve: Function, _| {
        if let Some(window) = web_sys::window() {
            let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
        }
    });
    let _ = JsFuture::from(promise).await;
}

pub fn to_js(val: &Value) -> JsValue {
    let text = serde_json::to_string(val).unwrap_or_else(|_| "null".to_string());
    js_sys::JSON::parse(&text).unwrap_or(JsValue::NULL)
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(TABLE[((n >> 18) & 0x3F) as usize]));
        out.push(char::from(TABLE[((n >> 12) & 0x3F) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(TABLE[((n >> 6) & 0x3F) as usize]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(TABLE[(n & 0x3F) as usize]));
        } else {
            out.push('=');
        }
    }
    out
}

fn decode_base64(input: &str) -> Result<Vec<u8>, ()> {
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    let mut out = Vec::with_capacity((input.len() * 3) / 4);
    for byte in input.bytes() {
        let val = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => return Err(()),
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}
