use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ictl_ui::{Rotation, ScreenSize, TapPoint, Tree, View};
use idevice::core_device::{
    AppServiceClient, GENERAL_PASTEBOARD, ImageFormat, PasteboardServiceClient,
    PasteboardSourceMetadata, PasteboardWriteItem, ScreenCaptureServiceClient,
};
use idevice::installation_proxy::InstallationProxyClient;
use idevice::{ReadWrite, RsdService};
use serde_json::{Value, json};

use crate::apps::{
    AppEntry, looks_like_bundle_id, parse_browse_result, parse_lookup_result, resolve_app,
};
use crate::hid::{HidClients, can_type_ascii};
use crate::media::ScreenMediaStream;
use crate::screen::{decode_hevc_to_shot, encode_screenshot};
use crate::tunnel::TunnelConnection;

const TEXT_UTIS: [&str; 3] = ["public.utf8-plain-text", "public.plain-text", "public.text"];
const INSTALLATION_PROXY_RSD_SERVICE: &str = "com.apple.mobile.installation_proxy.shim.remote";
const APPS_CACHE_TTL: Duration = Duration::from_secs(300);
const APPS_CACHE_REFRESH_MIN_AGE: Duration = Duration::from_secs(10);

pub struct BridgeSession {
    tunnel: TunnelConnection,
    ffmpeg_path: Option<PathBuf>,
    video_bitrate: u32,
    screen: ScreenSize,
    scale: f64,
    screen_verified: bool,
    rotation: Rotation,
    ax: Option<ictl_ax::Session<Box<dyn ReadWrite>>>,
    media: Option<ScreenMediaStream>,
    hid: Option<HidClients>,
    last_media_at: Option<tokio::time::Instant>,
    screenshot: Option<ScreenCaptureServiceClient<Box<dyn ReadWrite>>>,
    app_service: Option<AppServiceClient<Box<dyn ReadWrite>>>,
    paste_writer: Option<PasteboardServiceClient<Box<dyn ReadWrite>>>,
    paste_seq: i64,
    springboard_pid: Option<i64>,
    apps_cache: Option<(Instant, Vec<AppEntry>)>,
}

impl BridgeSession {
    pub fn new(
        tunnel: TunnelConnection,
        ffmpeg_path: Option<PathBuf>,
        video_bitrate: u32,
    ) -> Self {
        let (width, height, scale) = default_screen_for_product(tunnel.product_type.as_deref());
        Self {
            tunnel,
            ffmpeg_path,
            video_bitrate,
            screen: ScreenSize { width, height },
            scale,
            screen_verified: false,
            rotation: Rotation::Portrait,
            ax: None,
            media: None,
            hid: None,
            last_media_at: None,
            screenshot: None,
            app_service: None,
            paste_writer: None,
            paste_seq: 0,
            springboard_pid: None,
            apps_cache: None,
        }
    }

    /// Returns lightweight tunnel/RSD metadata immediately without probing AX or
    /// capturing a screenshot, eliminating 30s hello stalls on heavy apps.
    pub fn hello_info(&self) -> Value {
        let services = &self.tunnel.handshake.services;
        let has_ax = services.contains_key(ictl_ax::SERVICE);
        let has_hid = services.contains_key("com.apple.coredevice.hid.universalhidservice");
        let has_screen = services.contains_key("com.apple.coredevice.screencaptureservice");
        let has_app = services.contains_key("com.apple.coredevice.appservice");
        let has_installation_proxy = services.contains_key(INSTALLATION_PROXY_RSD_SERVICE);

        let orientation = if self.rotation.is_landscape() {
            "landscape"
        } else {
            "portrait"
        };

        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "endpoint": self.tunnel.endpoint,
            "udid": self.tunnel.udid,
            "name": self.tunnel.name,
            "product_type": self.tunnel.product_type,
            "ios_version": self.tunnel.os_version,
            "width": self.screen.width.round() as u32,
            "height": self.screen.height.round() as u32,
            "scale": self.scale,
            "screen_estimated": !self.screen_verified,
            "orientation": orientation,
            "ax_supported": has_ax,
            "has_hid": has_hid,
            "has_screen": has_screen,
            "has_app": has_app,
            "has_installation_proxy": has_installation_proxy,
            "has_ffmpeg": self.ffmpeg_path.is_some(),
        })
    }

    pub fn media_idle_deadline(&self, idle: Duration) -> Option<tokio::time::Instant> {
        if self.media.is_some() {
            self.last_media_at.map(|t| t + idle)
        } else {
            None
        }
    }

    /// Stops the phone's HEVC screen media stream and releases HID clients while
    /// keeping the lightweight RSD tunnel, AX, screenshot and app-list caches warm.
    pub async fn pause_media(&mut self) -> bool {
        self.hid = None;
        self.last_media_at = None;
        if let Some(m) = self.media.take() {
            m.stop().await;
            return true;
        }
        false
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
            self.screen_verified = true;
        }
    }

    fn sync_orientation_from_pixels(&mut self, px_w: u32, px_h: u32) {
        if px_w == 0 || px_h == 0 {
            return;
        }
        let landscape = px_w > px_h;
        if landscape != self.rotation.is_landscape() {
            let p_min = self.screen.width.min(self.screen.height);
            let p_max = self.screen.width.max(self.screen.height);
            if landscape {
                self.screen = ScreenSize {
                    width: p_max,
                    height: p_min,
                };
                self.rotation = Rotation::TopToLeft;
            } else {
                self.screen = ScreenSize {
                    width: p_min,
                    height: p_max,
                };
                self.rotation = Rotation::Portrait;
            }
        }
    }

    async fn ensure_ax(&mut self) -> Result<&ictl_ax::Session<Box<dyn ReadWrite>>, String> {
        if self.ax.as_ref().is_none_or(|s| s.is_closed()) {
            // A closed session still says goodbye when its stream is sound (an abandoned wait): otherwise the phone
            // goes on serving accessibility for a client that is gone
            if let Some(old) = self.ax.take() {
                old.close_within(Duration::from_millis(500)).await;
            }
            let port = self
                .tunnel
                .handshake
                .services
                .get(ictl_ax::SERVICE)
                .map(|s| s.port)
                .ok_or_else(|| format!("device RSD missing {}", ictl_ax::SERVICE))?;
            let stream = tokio::time::timeout(
                Duration::from_secs(5),
                self.tunnel.adapter.connect(port),
            )
            .await
            .map_err(|_| "ax connect timed out".to_string())?
            .map_err(|e| format!("ax tcp connect: {e}"))?;
            let boxed: Box<dyn ReadWrite> = Box::new(stream);
            let sess = ictl_ax::Session::connect(boxed, Duration::from_secs(6))
                .await
                .map_err(|e| format!("ax handshake: {e}"))?;
            self.ax = Some(sess);
        }
        Ok(self.ax.as_ref().unwrap())
    }

    async fn ensure_media(&mut self) -> Result<(), String> {
        if self.media.is_none() {
            let stream = ScreenMediaStream::start(
                &mut self.tunnel.adapter,
                &mut self.tunnel.handshake,
                self.video_bitrate,
            )
            .await?;
            // Store immediately so any cancellation from this point on can still
            // call `pause_media()` / `shutdown()` and stop the phone's encoder.
            self.media = Some(stream);
        }
        self.last_media_at = Some(tokio::time::Instant::now());
        Ok(())
    }

    async fn ensure_hid(&mut self) -> Result<&mut HidClients, String> {
        self.ensure_media().await?;
        if self.hid.is_none() {
            match HidClients::connect(&mut self.tunnel.adapter, &mut self.tunnel.handshake).await {
                Ok(h) => {
                    self.hid = Some(h);
                }
                Err(e) => {
                    self.pause_media().await;
                    return Err(e);
                }
            }
        }
        self.last_media_at = Some(tokio::time::Instant::now());
        Ok(self.hid.as_mut().unwrap())
    }

    async fn ensure_app_service(
        &mut self,
    ) -> Result<&mut AppServiceClient<Box<dyn ReadWrite>>, String> {
        if self.app_service.is_none() {
            let c = tokio::time::timeout(
                Duration::from_secs(8),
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
        let procs = tokio::time::timeout(Duration::from_secs(4), client.list_processes())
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

        let viewport = (self.screen.width > 100.0 && self.screen.height > 100.0)
            .then_some((self.screen.width, self.screen.height));
        let ax_res = async {
            let t0 = Instant::now();
            let ax = self.ensure_ax().await?;
            let app = ax
                .frontmost_app_within(Duration::from_secs(3))
                .await
                .map_err(|e| format!("frontmost_app: {e}"))?;
            let frontmost_ms = t0.elapsed().as_millis() as u64;
            let t_walk = Instant::now();
            let (els, cutoff) = ax
                .walk_report_in_viewport(app, 220, Duration::from_millis(3500), 0, viewport)
                .await
                .map_err(|e| format!("ax walk: {e}"))?;
            let walk_ms = t_walk.elapsed().as_millis() as u64;

            let mut overlays = Vec::new();
            let t_ov = Instant::now();
            if include_overlays
                && let Some(spid) = sb_pid
                && spid != app.pid
                && let Ok(sb_ref) = ax.app_object_within(spid, Duration::from_millis(800)).await
                && sb_ref.pid == spid
                && let Ok((ov, _)) = ax
                    .walk_children_report(
                        sb_ref,
                        24,
                        Duration::from_millis(500),
                        ictl_ax::tree::trait_bit::STATUS_BAR,
                    )
                    .await
            {
                overlays = ov;
            }
            let overlay_ms = t_ov.elapsed().as_millis() as u64;
            Ok::<_, String>((app, els, cutoff, overlays, frontmost_ms, walk_ms, overlay_ms))
        }
        .await;

        let (app, els, cutoff, overlays, frontmost_ms, walk_ms, overlay_ms) = match ax_res {
            Ok(v) => v,
            Err(e) => {
                // Drop stale/hung AX session so future snapshots reconnect cleanly.
                if let Some(old) = self.ax.take() {
                    old.close().await;
                }
                return Err(e);
            }
        };

        if let Some(f) = els.first().and_then(|e| e.frame) {
            self.update_screen_from_frame(f.2, f.3);
        }

        let screen = self.screen;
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
            let states = states_for_element(e);

            elements.push(json!({
                "ref": format!("e{idx}"),
                "role": role,
                "name": name,
                "value": value,
                "states": states,
                "actions": actions,
                "bounds": bounds,
            }));
        }

        let orientation = if self.rotation.is_landscape() {
            "landscape"
        } else {
            "portrait"
        };

        let mut context: Vec<&'static str> = Vec::new();
        if tree.loading {
            context.push("loading");
        }

        Ok(json!({
            "app": app_label,
            "window": app_label,
            "app_pid": app.pid,
            "width": screen.width.round() as u32,
            "height": screen.height.round() as u32,
            "orientation": orientation,
            "loading": tree.loading,
            "incomplete": cutoff.is_some() || tree.incomplete,
            "context": context,
            "elements": elements,
            "timing_ms": {
                "frontmost": frontmost_ms,
                "app_walk": walk_ms,
                "overlay_walk": overlay_ms,
                "raw_nodes": els.len(),
                "overlay_nodes": overlays.len(),
            },
        }))
    }

    pub async fn screenshot(
        &mut self,
        max_px: u32,
        format: &str,
        quality: u8,
    ) -> Result<Value, String> {
        self.screenshot_with_freshness(max_px, format, quality, None)
            .await
    }

    async fn screenshot_with_freshness(
        &mut self,
        max_px: u32,
        format: &str,
        quality: u8,
        min_captured_after: Option<Instant>,
    ) -> Result<Value, String> {
        let mut hevc_err: Option<String> = None;

        if let Some(ffmpeg) = self.ffmpeg_path.clone() {
            match self
                .screenshot_via_hevc(&ffmpeg, max_px, format, quality, min_captured_after)
                .await
            {
                Ok(v) => return Ok(v),
                Err(e) => {
                    tracing::warn!(
                        "HEVC screenshot failed, falling back to screencaptureservice: {e}"
                    );
                    hevc_err = Some(e);
                }
            }
        }

        match self
            .screenshot_via_png_fallback(max_px, format, quality)
            .await
        {
            Ok(v) => Ok(v),
            Err(png_err) => match hevc_err {
                Some(he) => Err(format!("hevc: {he}; png fallback: {png_err}")),
                None => Err(png_err),
            },
        }
    }

    async fn screenshot_via_hevc(
        &mut self,
        ffmpeg: &std::path::Path,
        max_px: u32,
        format: &str,
        quality: u8,
        min_captured_after: Option<Instant>,
    ) -> Result<Value, String> {
        self.ensure_media().await?;
        let feed = self
            .media
            .as_ref()
            .ok_or_else(|| "media stream unavailable".to_string())?
            .feed();
        let snap = feed.grab_snapshot(min_captured_after).await?;
        let logical = Some((self.screen.width, self.screen.height));
        let shot = decode_hevc_to_shot(ffmpeg, &snap.frames, logical, max_px, format, quality)
            .await?;
        self.sync_orientation_from_pixels(shot.width, shot.height);
        self.last_media_at = Some(tokio::time::Instant::now());

        Ok(json!({
            "format": shot.format,
            "base64": shot.base64,
            "width": shot.width,
            "height": shot.height,
            "raw_width": shot.raw_width,
            "raw_height": shot.raw_height,
            "logical_width": self.screen.width.round() as u32,
            "logical_height": self.screen.height.round() as u32,
            "frame_hash": shot.frame_hash,
            "source": "hevc",
        }))
    }

    async fn screenshot_via_png_fallback(
        &mut self,
        max_px: u32,
        format: &str,
        quality: u8,
    ) -> Result<Value, String> {
        let was_reused = self.screenshot.is_some();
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
            Err(_) => {
                // Never reconnect and send a second multi-MB PNG request after a timeout;
                // it only doubles the stall on slow/congested links.
                return Err("screenshot capture timed out after 12s".into());
            }
            Ok(Err(e)) if !was_reused => {
                return Err(format!("screenshot capture: {e}"));
            }
            Ok(Err(_)) => {
                // Reused connection closed/reset by peer: reconnect once cleanly.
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
                .map_err(|_| "screenshot capture timed out after reconnect".to_string())?
                .map_err(|e| format!("screenshot capture: {e}"))?;
                self.screenshot = Some(c2);
                data
            }
        };

        let shot = encode_screenshot(&png, max_px, format, quality)?;
        if shot.raw_width > 0 && shot.raw_height > 0 {
            let lw = (shot.raw_width as f64 / self.scale).round();
            let lh = (shot.raw_height as f64 / self.scale).round();
            let orient_changed = (lw > lh) != self.rotation.is_landscape();
            if !self.screen_verified || orient_changed {
                self.update_screen_from_frame(lw, lh);
            }
        }

        Ok(json!({
            "format": shot.format,
            "base64": shot.base64,
            "width": shot.width,
            "height": shot.height,
            "raw_width": shot.raw_width,
            "raw_height": shot.raw_height,
            "logical_width": self.screen.width.round() as u32,
            "logical_height": self.screen.height.round() as u32,
            "frame_hash": shot.frame_hash,
            "source": "png_fallback",
        }))
    }

    async fn fetch_apps_via_installation_proxy(&mut self) -> Result<Vec<AppEntry>, String> {
        if !self
            .tunnel
            .handshake
            .services
            .contains_key(INSTALLATION_PROXY_RSD_SERVICE)
        {
            return Err(format!("device RSD missing {INSTALLATION_PROXY_RSD_SERVICE}"));
        }

        // Fast path: `Browse` with minimal `ReturnAttributes` shrinks the response
        // from several megabytes to ~20 KB while preserving localized display names
        // and `SBAppTags` for hidden-service filtering.
        let mut opts = plist::Dictionary::new();
        opts.insert("ApplicationType".into(), plist::Value::String("Any".into()));
        opts.insert(
            "ReturnAttributes".into(),
            plist::Value::Array(vec![
                plist::Value::String("CFBundleIdentifier".into()),
                plist::Value::String("CFBundleDisplayName".into()),
                plist::Value::String("CFBundleName".into()),
                plist::Value::String("SBAppTags".into()),
                plist::Value::String("ApplicationType".into()),
            ]),
        );

        let browse_err = match tokio::time::timeout(
            Duration::from_secs(10),
            InstallationProxyClient::connect_rsd(
                &mut self.tunnel.adapter,
                &mut self.tunnel.handshake,
            ),
        )
        .await
        {
            Ok(Ok(mut proxy)) => match tokio::time::timeout(
                Duration::from_secs(12),
                proxy.browse(Some(plist::Value::Dictionary(opts))),
            )
            .await
            {
                Ok(Ok(items)) => {
                    let parsed = parse_browse_result(items);
                    if !parsed.is_empty() {
                        return Ok(parsed);
                    }
                    "installation_proxy browse returned empty list".to_string()
                }
                Ok(Err(e)) => format!("installation_proxy browse: {e}"),
                Err(_) => "installation_proxy browse timed out".to_string(),
            },
            Ok(Err(e)) => format!("installation_proxy connect: {e}"),
            Err(_) => "installation_proxy connect timed out".to_string(),
        };

        // Fallback path on installation_proxy: standard `Lookup` ("Any").
        let mut proxy = tokio::time::timeout(
            Duration::from_secs(10),
            InstallationProxyClient::connect_rsd(
                &mut self.tunnel.adapter,
                &mut self.tunnel.handshake,
            ),
        )
        .await
        .map_err(|_| format!("{browse_err}; lookup connect timed out"))?
        .map_err(|e| format!("{browse_err}; lookup connect: {e}"))?;

        let lookup = tokio::time::timeout(Duration::from_secs(20), proxy.get_apps(Some("Any"), None))
            .await
            .map_err(|_| format!("{browse_err}; lookup timed out"))?
            .map_err(|e| format!("{browse_err}; lookup: {e}"))?;
        let parsed = parse_lookup_result(lookup);
        if parsed.is_empty() {
            return Err(format!("{browse_err}; lookup returned empty list"));
        }
        Ok(parsed)
    }

    async fn fetch_apps_via_appservice(&mut self) -> Result<Vec<AppEntry>, String> {
        let client = self.ensure_app_service().await?;
        let list = tokio::time::timeout(
            Duration::from_secs(12),
            client.list_apps(false, true, false, false, true),
        )
        .await
        .map_err(|_| {
            self.app_service = None;
            "appservice list_apps timed out".to_string()
        })?
        .map_err(|e| {
            self.app_service = None;
            format!("appservice list_apps: {e}")
        })?;

        let mut out: Vec<AppEntry> = list
            .into_iter()
            .filter(|a| !a.bundle_identifier.is_empty())
            .map(|a| {
                let is_user = !a.bundle_identifier.starts_with("com.apple.");
                AppEntry {
                    bundle_id: a.bundle_identifier,
                    display_name: a.name.trim().to_owned(),
                    bundle_name: String::new(),
                    is_user,
                }
            })
            .collect();
        out.sort_by(|a, b| {
            b.is_user
                .cmp(&a.is_user)
                .then_with(|| a.primary_name().cmp(b.primary_name()))
                .then_with(|| a.bundle_id.cmp(&b.bundle_id))
        });
        Ok(out)
    }

    async fn ensure_apps_cache(&mut self, force_refresh: bool) -> Result<(), String> {
        let fresh = self
            .apps_cache
            .as_ref()
            .is_some_and(|(at, _)| at.elapsed() < APPS_CACHE_TTL);
        if !force_refresh && fresh {
            return Ok(());
        }

        let ip_err = match self.fetch_apps_via_installation_proxy().await {
            Ok(apps) => {
                self.apps_cache = Some((Instant::now(), apps));
                return Ok(());
            }
            Err(e) => {
                tracing::warn!("installation_proxy app list failed: {e}");
                e
            }
        };

        match self.fetch_apps_via_appservice().await {
            Ok(apps) => {
                self.apps_cache = Some((Instant::now(), apps));
                Ok(())
            }
            Err(as_err) => Err(format!(
                "failed to query installed apps (installation_proxy: {ip_err}; appservice: {as_err})"
            )),
        }
    }

    pub async fn list_apps(
        &mut self,
        include_system: bool,
        force_refresh: bool,
    ) -> Result<Value, String> {
        self.ensure_apps_cache(force_refresh).await?;
        let apps = self
            .apps_cache
            .as_ref()
            .map(|(_, v)| v.as_slice())
            .unwrap_or(&[]);
        let items: Vec<Value> = apps
            .iter()
            .filter(|a| include_system || a.is_user)
            .map(|a| {
                json!({
                    "bundle_id": a.bundle_id,
                    "name": a.primary_name(),
                    "display_name": a.display_name,
                    "bundle_name": a.bundle_name,
                    "type": if a.is_user { "user" } else { "system" },
                })
            })
            .collect();
        Ok(json!({ "count": items.len(), "apps": items }))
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
        if looks_like_bundle_id(query) {
            return Ok(query.to_string());
        }

        let cache_age = self.apps_cache.as_ref().map(|(at, _)| at.elapsed());
        self.ensure_apps_cache(false).await?;
        if let Some((_, apps)) = self.apps_cache.as_ref()
            && let Some(hit) = resolve_app(query, apps)
        {
            return Ok(hit.bundle_id.clone());
        }

        // If the cache was non-fresh when we missed, refresh once in case the app was just installed.
        if cache_age.is_some_and(|age| age >= APPS_CACHE_REFRESH_MIN_AGE) {
            self.ensure_apps_cache(true).await?;
            if let Some((_, apps)) = self.apps_cache.as_ref()
                && let Some(hit) = resolve_app(query, apps)
            {
                return Ok(hit.bundle_id.clone());
            }
        }

        let total = self.apps_cache.as_ref().map_or(0, |(_, v)| v.len());
        Err(format!(
            "app not found on device: {query:?} (searched {total} installed apps)"
        ))
    }

    pub async fn type_text(
        &mut self,
        text: &str,
        point: Option<(f64, f64)>,
        clear_first: bool,
    ) -> Result<(), String> {
        let screen = self.screen;
        let rotation = self.rotation;

        if let Some((x, y)) = point {
            let hid = self.ensure_hid().await?;
            hid.tap(x, y, screen, rotation).await?;
            self.last_media_at = Some(tokio::time::Instant::now());
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        if clear_first {
            let hid = self.ensure_hid().await?;
            let _ = hid.press_key("cmd+a").await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = hid.press_key("backspace").await;
            self.last_media_at = Some(tokio::time::Instant::now());
            tokio::time::sleep(Duration::from_millis(60)).await;
        }

        if can_type_ascii(text) {
            let hid = self.ensure_hid().await?;
            let r = hid.type_ascii(text).await;
            self.last_media_at = Some(tokio::time::Instant::now());
            return r;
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
        let r = hid.paste_shortcut().await;
        self.last_media_at = Some(tokio::time::Instant::now());
        r
    }

    pub async fn execute_action(&mut self, req: &Value) -> Result<Value, String> {
        let op = req.get("op").and_then(|v| v.as_str()).unwrap_or("");
        let screen = self.screen;
        let rotation = self.rotation;

        match op {
            "tap" => {
                let x = req.get("x").and_then(|v| v.as_f64()).ok_or("tap requires numeric x")?;
                let y = req.get("y").and_then(|v| v.as_f64()).ok_or("tap requires numeric y")?;
                let hid = self.ensure_hid().await?;
                hid.tap(x, y, screen, rotation).await?;
                self.last_media_at = Some(tokio::time::Instant::now());
                Ok(json!({ "ok": true }))
            }
            "double_tap" => {
                let x = req.get("x").and_then(|v| v.as_f64()).ok_or("double_tap requires numeric x")?;
                let y = req.get("y").and_then(|v| v.as_f64()).ok_or("double_tap requires numeric y")?;
                let hid = self.ensure_hid().await?;
                hid.double_tap(x, y, screen, rotation).await?;
                self.last_media_at = Some(tokio::time::Instant::now());
                Ok(json!({ "ok": true }))
            }
            "long_press" => {
                let x = req.get("x").and_then(|v| v.as_f64()).ok_or("long_press requires numeric x")?;
                let y = req.get("y").and_then(|v| v.as_f64()).ok_or("long_press requires numeric y")?;
                let duration_ms = req.get("duration_ms").and_then(|v| v.as_u64()).unwrap_or(800);
                let hid = self.ensure_hid().await?;
                hid.long_press(x, y, duration_ms, screen, rotation).await?;
                self.last_media_at = Some(tokio::time::Instant::now());
                Ok(json!({ "ok": true }))
            }
            "swipe" => {
                let duration_ms = req.get("duration_ms").and_then(|v| v.as_u64()).unwrap_or(350);
                let (from, to) = resolve_swipe_points(req, screen)?;
                let hid = self.ensure_hid().await?;
                hid.drag(from, to, duration_ms, screen, rotation).await?;
                self.last_media_at = Some(tokio::time::Instant::now());
                Ok(json!({ "ok": true }))
            }
            "type" => {
                let text = req.get("text").and_then(|v| v.as_str()).unwrap_or("");
                let clear_first = req
                    .get("clear_first")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let point = match (
                    req.get("x").and_then(|v| v.as_f64()),
                    req.get("y").and_then(|v| v.as_f64()),
                ) {
                    (Some(x), Some(y)) => Some((x, y)),
                    _ => None,
                };
                self.type_text(text, point, clear_first).await?;
                Ok(json!({ "ok": true }))
            }
            "key" => {
                let key = req.get("key").and_then(|v| v.as_str()).unwrap_or("");
                let hid = self.ensure_hid().await?;
                hid.press_key(key).await?;
                self.last_media_at = Some(tokio::time::Instant::now());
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
        let fallback_shot = req
            .get("fallback_shot_on_ax_err")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let max_px = req
            .get("max_px")
            .and_then(|v| v.as_u64())
            .unwrap_or(960) as u32;
        let fresh_shot = req
            .get("fresh_shot")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        let action_res = match self.execute_action(action_req).await {
            Ok(v) => v,
            Err(e) => {
                return Ok(json!({
                    "action": { "ok": false, "error": { "code": "ACTION_FAILED", "message": e } }
                }));
            }
        };
        let action_done_at = Instant::now();

        if settle_ms > 0 {
            tokio::time::sleep(Duration::from_millis(settle_ms)).await;
        }

        let mut out = serde_json::Map::new();
        out.insert("action".into(), action_res);

        let include_overlays = req
            .get("overlays")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let mut want_shot = need_shot;
        if need_tree {
            match self.snapshot(include_overlays).await {
                Ok(snap) => {
                    let empty = snap
                        .get("elements")
                        .and_then(|v| v.as_array())
                        .is_none_or(|a| a.is_empty());
                    if empty && fallback_shot {
                        want_shot = true;
                    }
                    out.insert("snapshot".into(), snap);
                }
                Err(e) => {
                    out.insert("snapshot_error".into(), Value::String(e));
                    if fallback_shot {
                        want_shot = true;
                    }
                }
            }
        }
        if want_shot {
            let freshness = if fresh_shot { Some(action_done_at) } else { None };
            match self
                .screenshot_with_freshness(max_px, "jpeg", 82, freshness)
                .await
            {
                Ok(shot) => {
                    out.insert("screenshot".into(), shot);
                }
                Err(e) => {
                    out.insert("screenshot_error".into(), Value::String(e));
                }
            }
        }

        Ok(Value::Object(out))
    }

    pub async fn shutdown(&mut self) {
        self.pause_media().await;
        // the farewell acknowledged (or timed out) and the stream let go before the tunnel goes: closing it drops
        // whatever it has not delivered yet
        if let Some(a) = self.ax.take() {
            a.close_and_release().await;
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

fn states_for_element(e: &ictl_ui::Element) -> Vec<&'static str> {
    let mut states = Vec::new();
    if e.selected {
        states.push("selected");
    }
    if e.disabled {
        states.push("disabled");
    }
    if e.focused {
        states.push("focused");
    }
    if matches!(e.kind.as_str(), "Switch" | "CheckBox") {
        let v = e.value.trim();
        if v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on") {
            states.push("checked");
        }
    }
    states
}

fn actions_for_kind(kind: &str) -> Vec<&'static str> {
    match kind {
        "TextField" | "SecureTextField" | "SearchField" | "TextView" => {
            vec!["Click", "SetValue"]
        }
        "Switch" | "CheckBox" => vec!["Click", "Toggle"],
        "StaticText" | "NavigationBar" | "StatusBar" | "ActivityIndicator"
        | "ProgressIndicator" | "PageIndicator" => vec!["Click"],
        _ => vec!["Click", "LongPress"],
    }
}

/// Fast logical point size + scale estimate by Apple `ProductType`, avoiding any
/// blocking AX or screenshot round-trip during `hello`. Verified & overridden on
/// the first real `snapshot` or `screenshot`.
pub fn default_screen_for_product(product_type: Option<&str>) -> (f64, f64, f64) {
    let pt = product_type.unwrap_or("").trim();
    match pt {
        "iPhone12,8" | "iPhone14,6" => (375.0, 667.0, 2.0),
        "iPhone12,1" => (414.0, 896.0, 2.0),
        "iPhone12,3" => (375.0, 812.0, 3.0),
        "iPhone12,5" => (414.0, 896.0, 3.0),
        "iPhone13,1" | "iPhone14,4" => (375.0, 812.0, 3.0),
        "iPhone13,2" | "iPhone13,3" | "iPhone14,2" | "iPhone14,5" | "iPhone14,7" | "iPhone17,5" => {
            (390.0, 844.0, 3.0)
        }
        "iPhone13,4" | "iPhone14,3" | "iPhone14,8" => (428.0, 926.0, 3.0),
        "iPhone15,2" | "iPhone15,4" | "iPhone16,1" | "iPhone17,3" => (393.0, 852.0, 3.0),
        "iPhone15,3" | "iPhone15,5" | "iPhone16,2" | "iPhone17,4" => (430.0, 932.0, 3.0),
        "iPhone17,1" | "iPhone18,1" | "iPhone18,3" => (402.0, 874.0, 3.0),
        "iPhone17,2" | "iPhone18,2" => (440.0, 956.0, 3.0),
        "iPhone18,4" => (420.0, 912.0, 3.0),
        p if p.starts_with("iPad") => (820.0, 1180.0, 2.0),
        _ => (393.0, 852.0, 3.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_known_iphone_and_ipad_logical_sizes() {
        assert_eq!(default_screen_for_product(Some("iPhone13,3")), (390.0, 844.0, 3.0));
        assert_eq!(default_screen_for_product(Some("iPhone15,2")), (393.0, 852.0, 3.0));
        assert_eq!(default_screen_for_product(Some("iPhone16,2")), (430.0, 932.0, 3.0));
        assert_eq!(default_screen_for_product(Some("iPhone17,2")), (440.0, 956.0, 3.0));
        assert_eq!(default_screen_for_product(Some("iPad14,3")), (820.0, 1180.0, 2.0));
        assert_eq!(default_screen_for_product(None), (393.0, 852.0, 3.0));
    }

    #[test]
    fn actions_drop_long_press_for_static_text_and_fields() {
        assert_eq!(actions_for_kind("StaticText"), vec!["Click"]);
        assert_eq!(actions_for_kind("TextField"), vec!["Click", "SetValue"]);
        assert_eq!(actions_for_kind("Switch"), vec!["Click", "Toggle"]);
        assert_eq!(actions_for_kind("Button"), vec!["Click", "LongPress"]);
    }

    #[test]
    fn states_propagate_selected_disabled_focused_and_checked() {
        let mut sel = ictl_ui::Element::default();
        sel.kind = "Cell".into();
        sel.selected = true;
        sel.focused = true;
        assert_eq!(states_for_element(&sel), vec!["selected", "focused"]);

        let mut sw = ictl_ui::Element::default();
        sw.kind = "Switch".into();
        sw.value = "1".into();
        sw.disabled = true;
        assert_eq!(states_for_element(&sw), vec!["disabled", "checked"]);
    }
}
