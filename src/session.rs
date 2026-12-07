use std::collections::HashSet;
use std::time::Duration;

use ictl_ui::{Rotation, ScreenSize, TapPoint, Tree, View};
use idevice::core_device::{
    AppListEntry, AppServiceClient, GENERAL_PASTEBOARD, ImageFormat, PasteboardServiceClient,
    PasteboardSourceMetadata, PasteboardWriteItem, ScreenCaptureServiceClient,
};
use idevice::{ReadWrite, RsdService};
use serde_json::{Value, json};

use crate::hid::{HidSession, can_type_ascii};
use crate::screen::encode_screenshot;
use crate::tunnel::TunnelConnection;

const TEXT_UTIS: [&str; 3] = ["public.utf8-plain-text", "public.plain-text", "public.text"];

pub struct BridgeSession {
    tunnel: TunnelConnection,
    screen: ScreenSize,
    rotation: Rotation,
    ax: Option<ictl_ax::Session<Box<dyn ReadWrite>>>,
    hid: Option<HidSession>,
    screenshot: Option<ScreenCaptureServiceClient<Box<dyn ReadWrite>>>,
    app_service: Option<AppServiceClient<Box<dyn ReadWrite>>>,
    paste_writer: Option<PasteboardServiceClient<Box<dyn ReadWrite>>>,
    paste_seq: i64,
    springboard_pid: Option<i64>,
    apps_cache: Option<Vec<AppListEntry>>,
}

impl BridgeSession {
    pub fn new(tunnel: TunnelConnection) -> Self {
        Self {
            tunnel,
            screen: ScreenSize {
                width: 0.0,
                height: 0.0,
            },
            rotation: Rotation::Portrait,
            ax: None,
            hid: None,
            screenshot: None,
            app_service: None,
            paste_writer: None,
            paste_seq: 0,
            springboard_pid: None,
            apps_cache: None,
        }
    }

    pub async fn hello_info(&mut self) -> Value {
        let has_ax = self.tunnel.handshake.services.contains_key(ictl_ax::SERVICE);
        let has_hid = self
            .tunnel
            .handshake
            .services
            .contains_key("com.apple.coredevice.hid.universalhidservice");
        let has_screen = self
            .tunnel
            .handshake
            .services
            .contains_key("com.apple.coredevice.screencaptureservice");
        let has_app = self
            .tunnel
            .handshake
            .services
            .contains_key("com.apple.coredevice.appservice");

        // Probe initial logical screen dimensions cleanly (AX root frame preferred,
        // fallback to screenshot pixel dimensions / device scale).
        if has_ax {
            let _ = self.probe_screen_from_ax().await;
        }
        if !self.has_screen_size() && has_screen {
            let _ = self.screenshot(320, "jpeg", 60).await;
        }

        let orientation = if self.rotation.is_landscape() {
            "landscape"
        } else {
            "portrait"
        };

        json!({
            "endpoint": self.tunnel.endpoint,
            "udid": self.tunnel.udid,
            "name": self.tunnel.name,
            "product_type": self.tunnel.product_type,
            "ios_version": self.tunnel.os_version,
            "width": self.screen.width.round() as u32,
            "height": self.screen.height.round() as u32,
            "orientation": orientation,
            "ax_supported": has_ax,
            "has_hid": has_hid,
            "has_screen": has_screen,
            "has_app": has_app,
        })
    }

    fn has_screen_size(&self) -> bool {
        self.screen.width > 1.0 && self.screen.height > 1.0
    }

    fn is_ipad(&self) -> bool {
        self.tunnel
            .product_type
            .as_deref()
            .is_some_and(|p| p.starts_with("iPad"))
    }

    fn update_screen_from_frame(&mut self, w: f64, h: f64) {
        if w > 1.0 && h > 1.0 && w.is_finite() && h.is_finite() {
            self.screen = ScreenSize {
                width: w,
                height: h,
            };
            self.rotation = if w > h {
                Rotation::TopToLeft
            } else {
                Rotation::Portrait
            };
        }
    }

    async fn probe_screen_from_ax(&mut self) -> Result<(), String> {
        let ax = self.ensure_ax().await?;
        let app = ax
            .frontmost_app_within(Duration::from_secs(4))
            .await
            .map_err(|e| format!("frontmost_app: {e}"))?;
        let (els, _) = ax
            .walk_report(app, 8, Duration::from_secs(2), 0)
            .await
            .map_err(|e| format!("ax probe: {e}"))?;
        if let Some(f) = els.first().and_then(|e| e.frame) {
            self.update_screen_from_frame(f.2, f.3);
        }
        Ok(())
    }

    async fn ensure_ax(&mut self) -> Result<&ictl_ax::Session<Box<dyn ReadWrite>>, String> {
        if self.ax.as_ref().is_none_or(|s| s.is_closed()) {
            self.ax = None;
            let port = self
                .tunnel
                .handshake
                .services
                .get(ictl_ax::SERVICE)
                .map(|s| s.port)
                .ok_or_else(|| format!("device RSD missing {}", ictl_ax::SERVICE))?;
            let stream = tokio::time::timeout(
                Duration::from_secs(8),
                self.tunnel.adapter.connect(port),
            )
            .await
            .map_err(|_| "ax connect timed out".to_string())?
            .map_err(|e| format!("ax tcp connect: {e}"))?;
            let boxed: Box<dyn ReadWrite> = Box::new(stream);
            let sess = ictl_ax::Session::connect(boxed, Duration::from_secs(10))
                .await
                .map_err(|e| format!("ax handshake: {e}"))?;
            self.ax = Some(sess);
        }
        Ok(self.ax.as_ref().unwrap())
    }

    async fn ensure_hid(&mut self) -> Result<&mut HidSession, String> {
        if self.hid.is_none() {
            let h = HidSession::open(&mut self.tunnel.adapter, &mut self.tunnel.handshake).await?;
            self.hid = Some(h);
        }
        Ok(self.hid.as_mut().unwrap())
    }

    async fn ensure_app_service(
        &mut self,
    ) -> Result<&mut AppServiceClient<Box<dyn ReadWrite>>, String> {
        if self.app_service.is_none() {
            let c = tokio::time::timeout(
                Duration::from_secs(10),
                AppServiceClient::connect_rsd(&mut self.tunnel.adapter, &mut self.tunnel.handshake),
            )
            .await
            .map_err(|_| "appservice connect timed out".to_string())?
            .map_err(|e| format!("appservice connect: {e}"))?;
            self.app_service = Some(c);
        }
        Ok(self.app_service.as_mut().unwrap())
    }

    async fn find_springboard_pid(&mut self) -> Option<i64> {
        if let Some(pid) = self.springboard_pid {
            return Some(pid);
        }
        let client = self.ensure_app_service().await.ok()?;
        let procs = tokio::time::timeout(Duration::from_secs(5), client.list_processes())
            .await
            .ok()?
            .ok()?;
        for p in procs {
            if let Some(exe) = p.executable_url.as_ref().map(|u| u.relative.as_str())
                && exe.ends_with("/SpringBoard.app/SpringBoard")
            {
                let pid = p.pid as i64;
                self.springboard_pid = Some(pid);
                return Some(pid);
            }
        }
        None
    }

    pub async fn snapshot(&mut self, include_overlays: bool) -> Result<Value, String> {
        let sb_pid = if include_overlays {
            self.find_springboard_pid().await
        } else {
            self.springboard_pid
        };

        let (app, els, cutoff, overlays) = {
            let ax = self.ensure_ax().await?;
            let app = ax
                .frontmost_app_within(Duration::from_secs(6))
                .await
                .map_err(|e| format!("frontmost_app: {e}"))?;
            let (els, cutoff) = ax
                .walk_report(app, 400, Duration::from_secs(5), 0)
                .await
                .map_err(|e| format!("ax walk: {e}"))?;

            let mut overlays = Vec::new();
            if include_overlays
                && let Some(spid) = sb_pid
                && spid != app.pid
                && let Ok(sb_ref) = ax.app_object_within(spid, Duration::from_secs(2)).await
                && sb_ref.pid == spid
                && let Ok((ov, _)) = ax
                    .walk_report(
                        sb_ref,
                        80,
                        Duration::from_secs(2),
                        ictl_ax::tree::trait_bit::STATUS_BAR,
                    )
                    .await
            {
                overlays = ov;
            }
            (app, els, cutoff, overlays)
        };

        if let Some(f) = els.first().and_then(|e| e.frame) {
            self.update_screen_from_frame(f.2, f.3);
        }
        if !self.has_screen_size() {
            let _ = self.screenshot(320, "jpeg", 60).await;
        }

        let screen = if self.has_screen_size() {
            self.screen
        } else {
            ScreenSize {
                width: 393.0,
                height: 852.0,
            }
        };
        let springboard_front = sb_pid == Some(app.pid);
        let app_label = els
            .first()
            .and_then(|e| {
                let l = e.label.trim();
                if !l.is_empty() {
                    return Some(l.to_string());
                }
                let id = e.identifier.trim();
                if !id.is_empty() {
                    return Some(id.to_string());
                }
                None
            })
            .unwrap_or_else(|| {
                if springboard_front {
                    "SpringBoard".into()
                } else {
                    format!("pid:{}", app.pid)
                }
            });

        let web = HashSet::new();
        let src = ictl_ax::node::to_node(
            &els,
            &overlays,
            screen.width,
            screen.height,
            &web,
            springboard_front,
        );
        let tree = Tree::of(
            &src,
            View {
                screen,
                rotation: Some(self.rotation),
            },
        );

        let mut elements = Vec::with_capacity(tree.elements.len());
        for (idx, e) in tree.elements.iter().enumerate() {
            let tap = tree.tap_point(e);
            if matches!(tap, TapPoint::Covered { .. }) {
                continue;
            }
            let bounds = match tap {
                TapPoint::Center(_) => json!({
                    "x": e.visible.x.round(),
                    "y": e.visible.y.round(),
                    "width": e.visible.w.round().max(1.0),
                    "height": e.visible.h.round().max(1.0),
                }),
                TapPoint::Moved { at: (tx, ty), .. } => {
                    // Center bounds around the unobstructed tap point so downstream
                    // center-of-bounds clicking hits the uncovered point cleanly.
                    let half_w = (e.visible.w / 2.0).min(20.0).max(2.0);
                    let half_h = (e.visible.h / 2.0).min(20.0).max(2.0);
                    json!({
                        "x": (tx - half_w).max(0.0).round(),
                        "y": (ty - half_h).max(0.0).round(),
                        "width": (half_w * 2.0).round(),
                        "height": (half_h * 2.0).round(),
                    })
                }
                TapPoint::Covered { .. } => unreachable!(),
            };

            let name = if !e.label.is_empty() {
                e.label.clone()
            } else if !e.name.is_empty() {
                e.name.clone()
            } else {
                String::new()
            };
            let value = if e.value.is_empty() {
                Value::Null
            } else {
                Value::String(e.value.clone())
            };
            let role = normalize_role(&e.kind);
            let actions = actions_for_kind(&e.kind);

            elements.push(json!({
                "ref": format!("e{idx}"),
                "role": role,
                "name": name,
                "value": value,
                "states": [],
                "actions": actions,
                "bounds": bounds,
            }));
        }

        let orientation = if self.rotation.is_landscape() {
            "landscape"
        } else {
            "portrait"
        };

        Ok(json!({
            "app": app_label,
            "window": app_label,
            "app_pid": app.pid,
            "width": screen.width.round() as u32,
            "height": screen.height.round() as u32,
            "orientation": orientation,
            "incomplete": cutoff.is_some() || tree.incomplete,
            "elements": elements,
        }))
    }

    pub async fn screenshot(
        &mut self,
        max_px: u32,
        format: &str,
        quality: u8,
    ) -> Result<Value, String> {
        let mut client = match self.screenshot.take() {
            Some(c) => c,
            None => tokio::time::timeout(
                Duration::from_secs(10),
                ScreenCaptureServiceClient::connect_rsd(
                    &mut self.tunnel.adapter,
                    &mut self.tunnel.handshake,
                ),
            )
            .await
            .map_err(|_| "screencaptureservice connect timed out".to_string())?
            .map_err(|e| format!("screencaptureservice connect: {e}"))?,
        };

        let png = match tokio::time::timeout(
            Duration::from_secs(12),
            client.take_screenshot(None, ImageFormat::Png),
        )
        .await
        {
            Ok(Ok(data)) => {
                self.screenshot = Some(client);
                data
            }
            _ => {
                let mut c2 = tokio::time::timeout(
                    Duration::from_secs(10),
                    ScreenCaptureServiceClient::connect_rsd(
                        &mut self.tunnel.adapter,
                        &mut self.tunnel.handshake,
                    ),
                )
                .await
                .map_err(|_| "screencaptureservice reconnect timed out".to_string())?
                .map_err(|e| format!("screencaptureservice reconnect: {e}"))?;
                let data = tokio::time::timeout(
                    Duration::from_secs(12),
                    c2.take_screenshot(None, ImageFormat::Png),
                )
                .await
                .map_err(|_| "screenshot capture timed out".to_string())?
                .map_err(|e| format!("screenshot capture: {e}"))?;
                self.screenshot = Some(c2);
                data
            }
        };

        let shot = encode_screenshot(&png, max_px, format, quality)?;
        if !self.has_screen_size() && shot.raw_width > 0 && shot.raw_height > 0 {
            let scale = if self.is_ipad() { 2.0 } else { 3.0 };
            self.update_screen_from_frame(
                (shot.raw_width as f64 / scale).round(),
                (shot.raw_height as f64 / scale).round(),
            );
        }

        Ok(json!({
            "format": shot.format,
            "base64": shot.base64,
            "width": shot.width,
            "height": shot.height,
            "raw_width": shot.raw_width,
            "raw_height": shot.raw_height,
        }))
    }

    pub async fn open_app(&mut self, app_query: &str) -> Result<Value, String> {
        let q = app_query.trim();
        if q.is_empty() {
            return Err("open_app requires non-empty app name or bundle_id".into());
        }
        let bundle_id = self.resolve_bundle_id(q).await?;
        let pid = {
            let client = self.ensure_app_service().await?;
            match tokio::time::timeout(
                Duration::from_secs(12),
                client.launch_application_with_payload_url(
                    &bundle_id,
                    &[],
                    false,
                    false,
                    None,
                    None,
                    None,
                    None,
                ),
            )
            .await
            {
                Ok(Ok(resp)) => resp.pid,
                Ok(Err(e)) => {
                    // Drop cached connection on error so next call reconnects cleanly.
                    self.app_service = None;
                    return Err(format!("launch {bundle_id}: {e}"));
                }
                Err(_) => {
                    self.app_service = None;
                    return Err(format!("launch {bundle_id} timed out"));
                }
            }
        };
        Ok(json!({ "app": bundle_id, "pid": pid }))
    }

    async fn resolve_bundle_id(&mut self, query: &str) -> Result<String, String> {
        if query.contains('.') && !query.contains(' ') {
            return Ok(query.to_string());
        }
        if let Some(known) = builtin_app_alias(query) {
            return Ok(known.to_string());
        }
        if self.apps_cache.is_none() {
            let client = self.ensure_app_service().await?;
            if let Ok(Ok(apps)) = tokio::time::timeout(
                Duration::from_secs(10),
                client.list_apps(false, true, false, false, true),
            )
            .await
            {
                self.apps_cache = Some(apps);
            }
        }
        if let Some(apps) = self.apps_cache.as_ref() {
            let needle = query.to_lowercase();
            if let Some(a) = apps
                .iter()
                .find(|a| a.name.to_lowercase() == needle || a.bundle_identifier.to_lowercase() == needle)
            {
                return Ok(a.bundle_identifier.clone());
            }
            if let Some(a) = apps
                .iter()
                .find(|a| a.name.to_lowercase().contains(&needle) || a.bundle_identifier.to_lowercase().contains(&needle))
            {
                return Ok(a.bundle_identifier.clone());
            }
        }
        Err(format!("app not found on device: {query:?}"))
    }

    pub async fn type_text(&mut self, text: &str, point: Option<(f64, f64)>) -> Result<(), String> {
        if !self.has_screen_size() {
            let _ = self.probe_screen_from_ax().await;
        }
        let screen = self.screen;
        let rotation = self.rotation;

        if let Some((x, y)) = point {
            let hid = self.ensure_hid().await?;
            hid.tap(x, y, screen, rotation).await?;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        if can_type_ascii(text) {
            let hid = self.ensure_hid().await?;
            return hid.type_ascii(text).await;
        }

        // Unicode / long text: write to CoreDevice pasteboard, then Cmd+V via Indigo HID.
        let _ = self.ensure_hid().await?;
        let mut writer = match self.paste_writer.take() {
            Some(w) => w,
            None => tokio::time::timeout(
                Duration::from_secs(10),
                PasteboardServiceClient::connect_rsd(
                    &mut self.tunnel.adapter,
                    &mut self.tunnel.handshake,
                ),
            )
            .await
            .map_err(|_| "pasteboard connect timed out".to_string())?
            .map_err(|e| format!("pasteboard connect: {e}"))?,
        };
        self.paste_seq += 1;
        let items = vec![PasteboardWriteItem {
            types: TEXT_UTIS.iter().map(|t| (*t).to_owned()).collect(),
            data: TEXT_UTIS
                .iter()
                .map(|t| ((*t).to_owned(), text.as_bytes().to_vec()))
                .collect(),
        }];
        let meta = PasteboardSourceMetadata {
            nonce: "forkagent-ios-bridge".into(),
            pasteboard_name: "forkagent-ios-bridge".into(),
            change_count: self.paste_seq,
        };
        let res = tokio::time::timeout(
            Duration::from_secs(10),
            writer.set_items(GENERAL_PASTEBOARD, &items, Some(&meta)),
        )
        .await;
        match res {
            Ok(Ok(())) => {
                self.paste_writer = Some(writer);
            }
            Ok(Err(e)) => return Err(format!("pasteboard set_items: {e}")),
            Err(_) => return Err("pasteboard set_items timed out".into()),
        }
        let hid = self.hid.as_mut().unwrap();
        hid.paste_shortcut().await
    }

    pub async fn execute_action(&mut self, req: &Value) -> Result<Value, String> {
        let op = req.get("op").and_then(|v| v.as_str()).unwrap_or("");
        if matches!(op, "tap" | "double_tap" | "long_press" | "swipe") && !self.has_screen_size() {
            let _ = self.probe_screen_from_ax().await;
            if !self.has_screen_size() {
                let _ = self.screenshot(320, "jpeg", 60).await;
            }
        }
        let screen = self.screen;
        let rotation = self.rotation;

        match op {
            "tap" => {
                let x = req.get("x").and_then(|v| v.as_f64()).ok_or("tap requires numeric x")?;
                let y = req.get("y").and_then(|v| v.as_f64()).ok_or("tap requires numeric y")?;
                let hid = self.ensure_hid().await?;
                hid.tap(x, y, screen, rotation).await?;
                Ok(json!({ "ok": true }))
            }
            "double_tap" => {
                let x = req.get("x").and_then(|v| v.as_f64()).ok_or("double_tap requires numeric x")?;
                let y = req.get("y").and_then(|v| v.as_f64()).ok_or("double_tap requires numeric y")?;
                let hid = self.ensure_hid().await?;
                hid.double_tap(x, y, screen, rotation).await?;
                Ok(json!({ "ok": true }))
            }
            "long_press" => {
                let x = req.get("x").and_then(|v| v.as_f64()).ok_or("long_press requires numeric x")?;
                let y = req.get("y").and_then(|v| v.as_f64()).ok_or("long_press requires numeric y")?;
                let duration_ms = req.get("duration_ms").and_then(|v| v.as_u64()).unwrap_or(800);
                let hid = self.ensure_hid().await?;
                hid.long_press(x, y, duration_ms, screen, rotation).await?;
                Ok(json!({ "ok": true }))
            }
            "swipe" => {
                let duration_ms = req.get("duration_ms").and_then(|v| v.as_u64()).unwrap_or(350);
                let (from, to) = resolve_swipe_points(req, screen)?;
                let hid = self.ensure_hid().await?;
                hid.drag(from, to, duration_ms, screen, rotation).await?;
                Ok(json!({ "ok": true }))
            }
            "type" => {
                let text = req.get("text").and_then(|v| v.as_str()).unwrap_or("");
                let point = match (
                    req.get("x").and_then(|v| v.as_f64()),
                    req.get("y").and_then(|v| v.as_f64()),
                ) {
                    (Some(x), Some(y)) => Some((x, y)),
                    _ => None,
                };
                self.type_text(text, point).await?;
                Ok(json!({ "ok": true }))
            }
            "key" => {
                let key = req.get("key").and_then(|v| v.as_str()).unwrap_or("");
                let hid = self.ensure_hid().await?;
                hid.press_key(key).await?;
                Ok(json!({ "ok": true }))
            }
            "open_app" => {
                let app = req.get("app").and_then(|v| v.as_str()).unwrap_or("");
                let data = self.open_app(app).await?;
                Ok(json!({ "ok": true, "data": data }))
            }
            other => Err(format!("unsupported action op: {other}")),
        }
    }

    pub async fn act_and_observe(&mut self, req: &Value) -> Result<Value, String> {
        let action_req = req
            .get("action")
            .ok_or_else(|| "act_and_observe requires action object".to_string())?;
        let settle_ms = req
            .get("settle_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(350)
            .min(5000);
        let need_tree = req
            .get("need_tree")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let need_shot = req
            .get("need_shot")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let max_px = req
            .get("max_px")
            .and_then(|v| v.as_u64())
            .unwrap_or(960) as u32;

        let action_res = match self.execute_action(action_req).await {
            Ok(v) => v,
            Err(e) => {
                return Ok(json!({
                    "action": { "ok": false, "error": { "code": "ACTION_FAILED", "message": e } }
                }));
            }
        };

        if settle_ms > 0 {
            tokio::time::sleep(Duration::from_millis(settle_ms)).await;
        }

        let mut out = serde_json::Map::new();
        out.insert("action".into(), action_res);

        if need_tree && let Ok(snap) = self.snapshot(true).await {
            out.insert("snapshot".into(), snap);
        }
        if need_shot && let Ok(shot) = self.screenshot(max_px, "jpeg", 82).await {
            out.insert("screenshot".into(), shot);
        }

        Ok(Value::Object(out))
    }

    pub async fn shutdown(&mut self) {
        if let Some(h) = self.hid.take() {
            h.close().await;
        }
        if let Some(a) = self.ax.take() {
            a.close().await;
        }
        self.screenshot = None;
        self.app_service = None;
        self.paste_writer = None;
        self.tunnel.close().await;
    }
}

fn resolve_swipe_points(req: &Value, screen: ScreenSize) -> Result<((f64, f64), (f64, f64)), String> {
    if let (Some(f), Some(t)) = (req.get("from"), req.get("to"))
        && let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
            f.get("x").and_then(|v| v.as_f64()),
            f.get("y").and_then(|v| v.as_f64()),
            t.get("x").and_then(|v| v.as_f64()),
            t.get("y").and_then(|v| v.as_f64()),
        )
    {
        return Ok(((x1, y1), (x2, y2)));
    }
    if !(screen.width > 1.0 && screen.height > 1.0) {
        return Err("screen size unknown for directional swipe".into());
    }
    let w = screen.width;
    let h = screen.height;
    let dir = req
        .get("direction")
        .and_then(|v| v.as_str())
        .unwrap_or("up")
        .to_ascii_lowercase();
    match dir.as_str() {
        "up" => Ok(((w * 0.5, h * 0.74), (w * 0.5, h * 0.26))),
        "down" => Ok(((w * 0.5, h * 0.28), (w * 0.5, h * 0.76))),
        "left" => Ok(((w * 0.82, h * 0.5), (w * 0.18, h * 0.5))),
        "right" => Ok(((w * 0.18, h * 0.5), (w * 0.82, h * 0.5))),
        other => Err(format!("unsupported swipe direction: {other}")),
    }
}

fn normalize_role(kind: &str) -> String {
    if kind.is_empty() {
        return "element".into();
    }
    let mut chars = kind.chars();
    match chars.next() {
        Some(first) => first.to_ascii_lowercase().to_string() + chars.as_str(),
        None => "element".into(),
    }
}

fn actions_for_kind(kind: &str) -> Vec<&'static str> {
    match kind {
        "TextField" | "SecureTextField" | "SearchField" | "TextView" => {
            vec!["Click", "SetValue", "LongPress"]
        }
        "Switch" | "CheckBox" => vec!["Click", "Toggle"],
        _ => vec!["Click", "LongPress"],
    }
}

fn builtin_app_alias(query: &str) -> Option<&'static str> {
    match query.trim().to_ascii_lowercase().as_str() {
        "settings" | "设置" => Some("com.apple.Preferences"),
        "safari" => Some("com.apple.mobilesafari"),
        "wechat" | "微信" => Some("com.tencent.xin"),
        "messages" | "sms" | "信息" | "短信" => Some("com.apple.MobileSMS"),
        "phone" | "电话" => Some("com.apple.mobilephone"),
        "camera" | "相机" => Some("com.apple.camera"),
        "photos" | "照片" | "相册" => Some("com.apple.mobileslideshow"),
        "notes" | "备忘录" => Some("com.apple.mobilenotes"),
        "clock" | "时钟" => Some("com.apple.mobiletimer"),
        "calendar" | "日历" => Some("com.apple.mobilecal"),
        "mail" | "邮件" => Some("com.apple.mobilemail"),
        "maps" | "地图" => Some("com.apple.Maps"),
        "app store" | "appstore" => Some("com.apple.AppStore"),
        "weather" | "天气" => Some("com.apple.weather"),
        "calculator" | "计算器" => Some("com.apple.calculator"),
        "files" | "文件" => Some("com.apple.DocumentsApp"),
        "shortcuts" | "快捷指令" => Some("com.apple.shortcuts"),
        _ => None,
    }
}
