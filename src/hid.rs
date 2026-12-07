use std::time::Duration;

use ictl_ui::{Rotation, ScreenSize};
use idevice::core_device::{
    CallInfoBlob, DEFAULT_SCREEN_VIDEO_BITRATE, DisplayServiceClient, build_liveness,
    build_screen_audio_offer, build_screen_video_offer, build_start_audio_parameters,
    build_start_video_parameters,
    hid::{
        ButtonState, IndigoHidClient, TOUCHSCREEN_STATE_CONTACT, TOUCHSCREEN_STATE_RELEASE,
        UniversalHidServiceClient,
    },
};
use idevice::rsd::RsdHandshake;
use idevice::tcp::handle::AdapterHandle;
use idevice::{ReadWrite, RsdService};

const CLIENT_SUPPORTED_FEATURES: u64 = 140;
const HID_MAX: f64 = 65535.0;
const KEY_LEFT_SHIFT: u64 = 0xE1;
const KEY_LEFT_GUI: u64 = 0xE3;

/// Keeps the CoreDevice screen media stream alive over `jktcp` userspace UDP.
/// Without an active media stream, iOS silently drops all HID events.
pub struct MediaGuard {
    client: DisplayServiceClient<Box<dyn ReadWrite>>,
    drain: tokio::task::JoinHandle<()>,
}

impl MediaGuard {
    pub async fn start(
        adapter: &mut AdapterHandle,
        handshake: &mut RsdHandshake,
    ) -> Result<Self, String> {
        let mut client = tokio::time::timeout(
            Duration::from_secs(10),
            DisplayServiceClient::connect_rsd(adapter, handshake),
        )
        .await
        .map_err(|_| "displayservice connect timed out".to_string())?
        .map_err(|e| format!("displayservice connect: {e}"))?;

        let audio_udp = adapter
            .bind_udp(0)
            .await
            .map_err(|e| format!("bind audio udp: {e}"))?;
        let video_udp = adapter
            .bind_udp(0)
            .await
            .map_err(|e| format!("bind video udp: {e}"))?;

        let receiver_ip = adapter.host_ip().to_string();
        let sender_ip = adapter.peer_ip().to_string();
        let audio_port = audio_udp.local_port();
        let video_port = video_udp.local_port();

        let call_info = CallInfoBlob {
            call_id: 0,
            client_version: 1,
            device_type: "Mac17,7".into(),
            framework_version: "2205.3.1".into(),
            os_version: "25F71".into(),
            device_name: None,
            audio_device_uid: None,
        };
        let session = uuid::Uuid::new_v4();

        let audio_call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
        let audio_offer = build_screen_audio_offer(&audio_call_id, &call_info)
            .map_err(|e| format!("audio offer: {e}"))?;
        let audio_params = build_start_audio_parameters(
            &receiver_ip,
            audio_port,
            &sender_ip,
            50000,
            audio_offer,
            CLIENT_SUPPORTED_FEATURES,
            session,
        );

        let video_call_id = uuid::Uuid::new_v4().to_string().to_uppercase();
        let ssrc = uuid::Uuid::new_v4().as_u128() as u32;
        // Keep video bitrate modest since we only hold the stream as a HID gate
        // and take screenshots via screencaptureservice.
        let bitrate = (DEFAULT_SCREEN_VIDEO_BITRATE / 4).max(500_000);
        let video_offer = build_screen_video_offer(&video_call_id, &call_info, ssrc, bitrate)
            .map_err(|e| format!("video offer: {e}"))?;
        let video_params = build_start_video_parameters(
            &receiver_ip,
            video_port,
            &sender_ip,
            50001,
            video_offer,
            CLIENT_SUPPORTED_FEATURES,
            1,
            session,
        );

        let started = tokio::time::timeout(Duration::from_secs(15), async {
            client
                .start_media_stream(audio_params)
                .await
                .map_err(|e| format!("start audio stream: {e}"))?;
            client
                .start_media_stream(video_params)
                .await
                .map_err(|e| format!("start video stream: {e}"))?;
            Ok::<(), String>(())
        })
        .await;

        match started {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = tokio::time::timeout(Duration::from_secs(5), client.stop_media_stream())
                    .await;
                return Err(e);
            }
            Err(_) => {
                let _ = tokio::time::timeout(Duration::from_secs(5), client.stop_media_stream())
                    .await;
                return Err("start media stream timed out".into());
            }
        }

        let drain = tokio::spawn(async move {
            let mut peer_video_port: Option<u16> = None;
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    r = audio_udp.recv() => {
                        if r.is_err() {
                            break;
                        }
                    }
                    r = video_udp.recv() => {
                        match r {
                            Ok(dg) => {
                                peer_video_port = Some(dg.source_port);
                            }
                            Err(_) => break,
                        }
                    }
                    _ = tick.tick() => {
                        if let Some(dst_port) = peer_video_port {
                            let pkt = build_liveness(ssrc, "forkagent-ios-bridge", &[]);
                            let _ = video_udp.send_to(dst_port, pkt).await;
                        }
                    }
                }
            }
        });

        Ok(Self { client, drain })
    }

    pub async fn stop(mut self) {
        self.drain.abort();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.client.stop_media_stream()).await;
    }
}

pub struct HidSession {
    media: MediaGuard,
    touch: UniversalHidServiceClient<Box<dyn ReadWrite>>,
    indigo: IndigoHidClient<Box<dyn ReadWrite>>,
}

impl HidSession {
    pub async fn open(
        adapter: &mut AdapterHandle,
        handshake: &mut RsdHandshake,
    ) -> Result<Self, String> {
        let media = MediaGuard::start(adapter, handshake).await?;
        tokio::time::sleep(Duration::from_millis(250)).await;

        let touch = match tokio::time::timeout(
            Duration::from_secs(10),
            UniversalHidServiceClient::connect_rsd(adapter, handshake),
        )
        .await
        {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => {
                media.stop().await;
                return Err(format!("universalhidservice connect: {e}"));
            }
            Err(_) => {
                media.stop().await;
                return Err("universalhidservice connect timed out".into());
            }
        };

        let indigo = match tokio::time::timeout(
            Duration::from_secs(10),
            IndigoHidClient::connect_rsd(adapter, handshake),
        )
        .await
        {
            Ok(Ok(i)) => i,
            Ok(Err(e)) => {
                media.stop().await;
                return Err(format!("indigo hid connect: {e}"));
            }
            Err(_) => {
                media.stop().await;
                return Err("indigo hid connect timed out".into());
            }
        };

        Ok(Self {
            media,
            touch,
            indigo,
        })
    }

    pub async fn tap(
        &mut self,
        x: f64,
        y: f64,
        screen: ScreenSize,
        rotation: Rotation,
    ) -> Result<(), String> {
        let (hx, hy) = map_point((x, y), screen, rotation)?;
        tokio::time::timeout(Duration::from_secs(10), self.touch.tap(hx, hy))
            .await
            .map_err(|_| "HID tap timed out".to_string())?
            .map_err(|e| format!("HID tap: {e}"))
    }

    pub async fn double_tap(
        &mut self,
        x: f64,
        y: f64,
        screen: ScreenSize,
        rotation: Rotation,
    ) -> Result<(), String> {
        self.tap(x, y, screen, rotation).await?;
        tokio::time::sleep(Duration::from_millis(80)).await;
        self.tap(x, y, screen, rotation).await
    }

    pub async fn long_press(
        &mut self,
        x: f64,
        y: f64,
        duration_ms: u64,
        screen: ScreenSize,
        rotation: Rotation,
    ) -> Result<(), String> {
        let (hx, hy) = map_point((x, y), screen, rotation)?;
        let held = Duration::from_millis(duration_ms.clamp(200, 15_000));
        let fut = async {
            let end = tokio::time::Instant::now() + held;
            self.touch
                .send_touchscreen(TOUCHSCREEN_STATE_CONTACT, hx, hy, None)
                .await
                .map_err(|e| format!("HID long_press down: {e}"))?;
            while tokio::time::Instant::now() < end {
                let step = Duration::from_millis(100).min(end - tokio::time::Instant::now());
                tokio::time::sleep(step).await;
                self.touch
                    .send_touchscreen(TOUCHSCREEN_STATE_CONTACT, hx, hy, None)
                    .await
                    .map_err(|e| format!("HID long_press hold: {e}"))?;
            }
            self.touch
                .send_touchscreen(TOUCHSCREEN_STATE_RELEASE, hx, hy, None)
                .await
                .map_err(|e| format!("HID long_press up: {e}"))?;
            Ok::<(), String>(())
        };
        tokio::time::timeout(held + Duration::from_secs(10), fut)
            .await
            .map_err(|_| "HID long_press timed out".to_string())?
    }

    pub async fn drag(
        &mut self,
        from: (f64, f64),
        to: (f64, f64),
        duration_ms: u64,
        screen: ScreenSize,
        rotation: Rotation,
    ) -> Result<(), String> {
        let (x1, y1) = map_point(from, screen, rotation)?;
        let (x2, y2) = map_point(to, screen, rotation)?;
        let ms = duration_ms.clamp(120, 10_000);
        let steps = ((ms as f64 / 20.0).round() as u32).max(10);
        tokio::time::timeout(
            Duration::from_millis(ms) + Duration::from_secs(10),
            self.touch.drag(x1, y1, x2, y2, steps, 20),
        )
        .await
        .map_err(|_| "HID swipe timed out".to_string())?
        .map_err(|e| format!("HID swipe: {e}"))
    }

    pub async fn press_key(&mut self, key: &str) -> Result<(), String> {
        let k = key.trim().to_ascii_lowercase();
        match k.as_str() {
            "home" => self.press_button(0x0C, 0x40, 80).await,
            "lock" | "power" => self.press_button(0x0C, 0x30, 200).await,
            "volume_up" | "volume-up" => self.press_button(0x0C, 0xE9, 80).await,
            "volume_down" | "volume-down" => self.press_button(0x0C, 0xEA, 80).await,
            "enter" | "return" => self.tap_keyboard(0x28, false).await,
            "escape" | "esc" => self.tap_keyboard(0x29, false).await,
            "backspace" | "delete" => self.tap_keyboard(0x2A, false).await,
            "tab" => self.tap_keyboard(0x2B, false).await,
            "space" => self.tap_keyboard(0x2C, false).await,
            "right" | "arrowright" => self.tap_keyboard(0x4F, false).await,
            "left" | "arrowleft" => self.tap_keyboard(0x50, false).await,
            "down" | "arrowdown" => self.tap_keyboard(0x51, false).await,
            "up" | "arrowup" => self.tap_keyboard(0x52, false).await,
            "cmd+a" | "select_all" => self.cmd_combo(0x04).await,
            "cmd+c" | "copy" => self.cmd_combo(0x06).await,
            "cmd+v" | "paste" => self.cmd_combo(0x19).await,
            "cmd+x" | "cut" => self.cmd_combo(0x1B).await,
            "cmd+z" | "undo" => self.cmd_combo(0x1D).await,
            other => Err(format!("unsupported iOS key: {other}")),
        }
    }

    pub async fn paste_shortcut(&mut self) -> Result<(), String> {
        self.cmd_combo(0x19).await
    }

    pub async fn type_ascii(&mut self, text: &str) -> Result<(), String> {
        let mut keys = Vec::with_capacity(text.len());
        for c in text.chars() {
            match ascii_to_usage(c) {
                Some(pair) => keys.push(pair),
                None => return Err(format!("non-ASCII character {c:?}")),
            }
        }
        for (usage, shift) in keys {
            self.tap_keyboard(usage, shift).await?;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }

    async fn press_button(&mut self, page: u64, usage: u64, hold_ms: u64) -> Result<(), String> {
        self.indigo
            .send_button(page, usage, ButtonState::Down)
            .await
            .map_err(|e| format!("HID button down: {e}"))?;
        tokio::time::sleep(Duration::from_millis(hold_ms)).await;
        self.indigo
            .send_button(page, usage, ButtonState::Up)
            .await
            .map_err(|e| format!("HID button up: {e}"))
    }

    async fn tap_keyboard(&mut self, usage: u64, shift: bool) -> Result<(), String> {
        if shift {
            self.indigo
                .send_keyboard(KEY_LEFT_SHIFT, ButtonState::Down)
                .await
                .map_err(|e| format!("HID shift down: {e}"))?;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let r = async {
            self.indigo
                .send_keyboard(usage, ButtonState::Down)
                .await
                .map_err(|e| format!("HID key down: {e}"))?;
            tokio::time::sleep(Duration::from_millis(20)).await;
            self.indigo
                .send_keyboard(usage, ButtonState::Up)
                .await
                .map_err(|e| format!("HID key up: {e}"))
        }
        .await;
        if shift {
            let _ = self
                .indigo
                .send_keyboard(KEY_LEFT_SHIFT, ButtonState::Up)
                .await;
        }
        r
    }

    async fn cmd_combo(&mut self, usage: u64) -> Result<(), String> {
        self.indigo
            .send_keyboard(KEY_LEFT_GUI, ButtonState::Down)
            .await
            .map_err(|e| format!("HID cmd down: {e}"))?;
        tokio::time::sleep(Duration::from_millis(40)).await;
        let r = async {
            self.indigo
                .send_keyboard(usage, ButtonState::Down)
                .await
                .map_err(|e| format!("HID combo key down: {e}"))?;
            tokio::time::sleep(Duration::from_millis(40)).await;
            self.indigo
                .send_keyboard(usage, ButtonState::Up)
                .await
                .map_err(|e| format!("HID combo key up: {e}"))
        }
        .await;
        let _ = self
            .indigo
            .send_keyboard(KEY_LEFT_GUI, ButtonState::Up)
            .await;
        r
    }

    pub async fn close(self) {
        self.media.stop().await;
    }
}

pub fn can_type_ascii(text: &str) -> bool {
    !text.is_empty() && text.len() <= 48 && text.chars().all(|c| ascii_to_usage(c).is_some())
}

pub fn map_point(p: (f64, f64), screen: ScreenSize, rotation: Rotation) -> Result<(u16, u16), String> {
    if !(p.0.is_finite() && p.1.is_finite()) {
        return Err(format!("invalid point ({}, {})", p.0, p.1));
    }
    if !(screen.width.is_finite()
        && screen.height.is_finite()
        && screen.width > 0.0
        && screen.height > 0.0)
    {
        return Err("screen size is unknown; take a snapshot or screenshot first".into());
    }
    let portrait = screen.portrait();
    let (x, y) = rotation.to_portrait(p, portrait);
    let norm = |v: f64, max: f64| (v / max * HID_MAX).round().clamp(0.0, HID_MAX) as u16;
    Ok((norm(x, portrait.width), norm(y, portrait.height)))
}

pub fn ascii_to_usage(c: char) -> Option<(u64, bool)> {
    Some(match c {
        'a'..='z' => (0x04 + (c as u64 - 'a' as u64), false),
        'A'..='Z' => (0x04 + (c as u64 - 'A' as u64), true),
        '1'..='9' => (0x1E + (c as u64 - '1' as u64), false),
        '0' => (0x27, false),
        '\n' => (0x28, false),
        '\t' => (0x2B, false),
        ' ' => (0x2C, false),
        '!' => (0x1E, true),
        '@' => (0x1F, true),
        '#' => (0x20, true),
        '$' => (0x21, true),
        '%' => (0x22, true),
        '^' => (0x23, true),
        '&' => (0x24, true),
        '*' => (0x25, true),
        '(' => (0x26, true),
        ')' => (0x27, true),
        '-' => (0x2D, false),
        '_' => (0x2D, true),
        '=' => (0x2E, false),
        '+' => (0x2E, true),
        '[' => (0x2F, false),
        '{' => (0x2F, true),
        ']' => (0x30, false),
        '}' => (0x30, true),
        '\\' => (0x31, false),
        '|' => (0x31, true),
        ';' => (0x33, false),
        ':' => (0x33, true),
        '\'' => (0x34, false),
        '"' => (0x34, true),
        '`' => (0x35, false),
        '~' => (0x35, true),
        ',' => (0x36, false),
        '<' => (0x36, true),
        '.' => (0x37, false),
        '>' => (0x37, true),
        '/' => (0x38, false),
        '?' => (0x38, true),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_portrait_points_to_hid() {
        let s = ScreenSize {
            width: 393.0,
            height: 852.0,
        };
        assert_eq!(map_point((0.0, 0.0), s, Rotation::Portrait).unwrap(), (0, 0));
        assert_eq!(
            map_point((393.0, 852.0), s, Rotation::Portrait).unwrap(),
            (65535, 65535)
        );
        assert_eq!(
            map_point((196.5, 426.0), s, Rotation::Portrait).unwrap(),
            (32768, 32768)
        );
    }

    #[test]
    fn classifies_ascii_vs_unicode() {
        assert!(can_type_ascii("hello@example.com"));
        assert!(!can_type_ascii("你好世界"));
        assert!(!can_type_ascii(""));
    }
}
