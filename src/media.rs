//! CoreDevice HEVC screen media stream (RFC 7798 RTP over `jktcp` userspace UDP).
//!
//! Serves two roles in `forkagent-ios-bridge`:
//! 1. Keeps the iOS screen-sharing session alive (required for HID events to be accepted).
//! 2. Reassembles incoming HEVC Annex-B frames (caching VPS/SPS/PPS and prepending them
//!    onto requested IDR keyframes) so screenshots pull a 20-80 KB HEVC keyframe instead
//!    of a 2.5-4 MB raw PNG over `screencaptureservice`.
//!
//! Packet reordering, RFC 7798 depacketization, parameter-set caching, and RTCP feedback
//! (`build_frame_ack`, `build_rctl`, `build_liveness`, `build_keyframe_request`) are
//! adapted from `iphone-control` (`ictl-device/src/media.rs`, MIT) and `idevice`
//! (`tools/src/coredevice_stream.rs`, MIT).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use idevice::core_device::{
    CallInfoBlob, DisplayServiceClient, RtpPacket, build_frame_ack, build_keyframe_request,
    build_liveness, build_rctl, build_screen_audio_offer, build_screen_video_offer,
    build_start_audio_parameters, build_start_video_parameters, is_rtcp,
};
use idevice::rsd::RsdHandshake;
use idevice::tcp::handle::{AdapterHandle, UdpSocketHandle};
use idevice::{ReadWrite, RsdService};
use tokio::sync::{mpsc, watch};

/// Default video bitrate ceiling (1.2 Mbps): sharp enough for small UI text in
/// screenshots while keeping phone thermals and WAN bandwidth modest.
pub const DEFAULT_VIDEO_BITRATE: u32 = 1_200_000;
const CLIENT_SUPPORTED_FEATURES: u64 = 140;
const STEP_TIMEOUT: Duration = Duration::from_secs(10);
/// Minimum interval between outbound PLI/FIR keyframe requests.
const KEYFRAME_MIN_INTERVAL: Duration = Duration::from_millis(250);
const MAX_REORDER_BUFFER: usize = 128;
const STARTUP_KEY_HOLD_PACKETS: usize = 8;
const STARTUP_KEY_HOLD_WINDOW: Duration = Duration::from_millis(150);
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
const MAX_STORED_DELTAS: usize = 48;
const MAX_STORED_DELTA_BYTES: usize = 2 * 1024 * 1024;
const HEVC_NAL_HEADER_LEN: usize = 2;
const NAL_TYPE_AP: u8 = 48;
const NAL_TYPE_FU: u8 = 49;

/// One complete Annex-B HEVC frame. Keyframes always carry leading VPS/SPS/PPS.
#[derive(Debug, Clone)]
pub struct ScreenFrame {
    pub key: bool,
    pub data: Arc<Vec<u8>>,
}

/// Snapshot of decodable Annex-B HEVC frames (either one standalone IDR keyframe
/// or an IDR followed by its contiguous delta frames).
#[derive(Debug, Clone)]
pub struct FrameSnapshot {
    pub frames: Vec<Arc<Vec<u8>>>,
}

#[derive(Default)]
struct FrameStore {
    keyframe: Option<Arc<Vec<u8>>>,
    deltas: Vec<Arc<Vec<u8>>>,
    delta_bytes: usize,
    /// True if a delta frame was dropped/skipped since `keyframe`, meaning
    /// subsequent deltas cannot be decoded cleanly until the next IDR arrives.
    chain_broken: bool,
    key_seq: u64,
    last_key_at: Option<Instant>,
    last_frame_at: Option<Instant>,
}

impl FrameStore {
    fn push(&mut self, frame: ScreenFrame, now: Instant) -> (Option<u64>, bool) {
        if frame.key {
            self.keyframe = Some(frame.data);
            self.deltas.clear();
            self.delta_bytes = 0;
            self.chain_broken = false;
            self.key_seq = self.key_seq.saturating_add(1);
            self.last_key_at = Some(now);
            self.last_frame_at = Some(now);
            return (Some(self.key_seq), false);
        }
        if self.keyframe.is_none() || self.chain_broken {
            return (None, false);
        }
        let len = frame.data.len();
        if self.deltas.len() >= MAX_STORED_DELTAS || self.delta_bytes + len > MAX_STORED_DELTA_BYTES
        {
            self.chain_broken = true;
            return (None, true);
        }
        self.delta_bytes += len;
        self.deltas.push(frame.data);
        self.last_frame_at = Some(now);
        (None, false)
    }

    fn mark_gap(&mut self) {
        self.chain_broken = true;
    }

    fn snapshot(&self) -> Option<FrameSnapshot> {
        let key = self.keyframe.as_ref()?.clone();
        let mut frames = Vec::with_capacity(1 + self.deltas.len());
        frames.push(key);
        if !self.chain_broken {
            for d in &self.deltas {
                frames.push(d.clone());
            }
        }
        Some(FrameSnapshot { frames })
    }

    fn keyframe_only(&self) -> Option<FrameSnapshot> {
        let key = self.keyframe.as_ref()?.clone();
        Some(FrameSnapshot { frames: vec![key] })
    }
}

/// Cloneable handle for pulling on-demand HEVC keyframes from an active [`ScreenMediaStream`].
#[derive(Clone)]
pub struct ScreenFeed {
    store: Arc<Mutex<FrameStore>>,
    key_seq_rx: watch::Receiver<u64>,
    keyframe_tx: mpsc::UnboundedSender<()>,
}

impl ScreenFeed {
    pub fn request_keyframe(&self) {
        let _ = self.keyframe_tx.send(());
    }

    /// Requests a fresh frame from the phone's active HEVC stream.
    ///
    /// - When `min_captured_after` is `Some(after)` (post-action freshness barrier):
    ///   1. If an intact GOP already received a keyframe or delta at/after `after`
    ///      (normal case after `settle_ms` when the UI changed), returns it immediately
    ///      (0 ms extra wait; ffmpeg decodes to the latest frame).
    ///   2. Otherwise requests a fresh IDR and waits (600 ms when GOP is intact, 1200 ms
    ///      when `chain_broken` to recover over WAN/Tailscale, 3500 ms on cold start).
    ///   3. If the GOP is intact (`!chain_broken`) and no new pixels arrived over the
    ///      entire settle + PLI window, the screen is genuinely static: returns the intact
    ///      HEVC GOP instead of falling back to a 2-4 MB `screencaptureservice` PNG over WAN.
    ///   4. Only returns an error (triggering PNG fallback) if `chain_broken` failed to
    ///      recover an IDR or cold start never received a first keyframe.
    /// - When `min_captured_after` is `None`:
    ///   if a fresh keyframe arrived within 60 ms, returns it immediately; if an intact
    ///   prior GOP exists, waits up to 250 ms for a fresh IDR before decoding the live GOP;
    ///   on cold start waits up to 3500 ms with periodic PLI/FIR nudges.
    pub async fn grab_snapshot(
        &self,
        min_captured_after: Option<Instant>,
    ) -> Result<FrameSnapshot, String> {
        let (before_key_seq, has_prior, was_broken, immediate) = {
            let g = self.store.lock().unwrap_or_else(|p| p.into_inner());
            let snap = match min_captured_after {
                Some(after) => {
                    if g.last_key_at.is_some_and(|t| t >= after) {
                        g.keyframe_only()
                    } else if !g.chain_broken && g.last_frame_at.is_some_and(|t| t >= after) {
                        g.snapshot()
                    } else {
                        None
                    }
                }
                None => {
                    if g.last_key_at
                        .is_some_and(|t| t.elapsed() < Duration::from_millis(60))
                    {
                        g.keyframe_only()
                    } else {
                        None
                    }
                }
            };
            (g.key_seq, g.keyframe.is_some(), g.chain_broken, snap)
        };

        if let Some(snap) = immediate {
            return Ok(snap);
        }

        self.request_keyframe();
        let mut rx = self.key_seq_rx.clone();

        if let Some(after) = min_captured_after {
            let budget = if !has_prior {
                Duration::from_millis(3500)
            } else if was_broken {
                Duration::from_millis(1200)
            } else {
                Duration::from_millis(600)
            };
            let nudge = if !has_prior {
                Duration::from_millis(700)
            } else {
                Duration::from_millis(300)
            };
            let deadline = tokio::time::Instant::now() + budget;
            loop {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    break;
                }
                let step = nudge.min(deadline - now);
                match tokio::time::timeout(step, rx.wait_for(|&seq| seq > before_key_seq)).await {
                    Ok(Ok(_)) => {
                        let g = self.store.lock().unwrap_or_else(|p| p.into_inner());
                        if g.last_key_at.is_some_and(|t| t >= after)
                            && let Some(snap) = g.keyframe_only()
                        {
                            return Ok(snap);
                        }
                    }
                    Ok(Err(_)) => {
                        return Err(
                            "HEVC media receiver closed while awaiting post-action frame".into(),
                        );
                    }
                    Err(_) => {
                        let g = self.store.lock().unwrap_or_else(|p| p.into_inner());
                        if !g.chain_broken
                            && g.last_frame_at.is_some_and(|t| t >= after)
                            && let Some(snap) = g.snapshot()
                        {
                            return Ok(snap);
                        }
                        drop(g);
                        self.request_keyframe();
                    }
                }
            }
            let g = self.store.lock().unwrap_or_else(|p| p.into_inner());
            if !g.chain_broken
                && let Some(snap) = g.snapshot()
            {
                // Intact GOP with zero new deltas over settle + PLI window => screen truly static;
                // stay on HEVC instead of downloading a 2-4 MB PNG over Tailscale/WAN.
                return Ok(snap);
            }
            return Err("stale HEVC frame after action (stream broken or cold start)".into());
        }

        if has_prior {
            let wait_ms = {
                let g = self.store.lock().unwrap_or_else(|p| p.into_inner());
                if g.chain_broken { 800 } else { 250 }
            };
            let waited = tokio::time::timeout(
                Duration::from_millis(wait_ms),
                rx.wait_for(|&seq| seq > before_key_seq),
            )
            .await;
            let g = self.store.lock().unwrap_or_else(|p| p.into_inner());
            if matches!(waited, Ok(Ok(_)))
                && let Some(snap) = g.keyframe_only()
            {
                return Ok(snap);
            }
            if let Some(snap) = g.snapshot() {
                return Ok(snap);
            }
            return Err("HEVC frame store unexpectedly empty".into());
        }

        // Cold start: wait up to 3.5s for the first complete IDR, nudging every 700ms.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(3500);
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let step = Duration::from_millis(700).min(deadline - now);
            match tokio::time::timeout(step, rx.wait_for(|&seq| seq > before_key_seq)).await {
                Ok(Ok(_)) => {
                    let g = self.store.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(snap) = g.keyframe_only() {
                        return Ok(snap);
                    }
                }
                Ok(Err(_)) => {
                    return Err("HEVC media receiver closed before first keyframe".into());
                }
                Err(_) => {
                    self.request_keyframe();
                }
            }
        }
        Err("no HEVC keyframe arrived within 3.5s".into())
    }
}

/// Active CoreDevice screen media stream (both HID gate and HEVC screenshot feed).
pub struct ScreenMediaStream {
    client: DisplayServiceClient<Box<dyn ReadWrite>>,
    receive: tokio::task::JoinHandle<()>,
    feed: ScreenFeed,
}

impl Drop for ScreenMediaStream {
    fn drop(&mut self) {
        self.receive.abort();
    }
}

impl ScreenMediaStream {
    pub async fn start(
        adapter: &mut AdapterHandle,
        handshake: &mut RsdHandshake,
        max_bitrate: u32,
    ) -> Result<Self, String> {
        let mut client = tokio::time::timeout(
            STEP_TIMEOUT,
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
        let bitrate = max_bitrate.clamp(500_000, 6_000_000);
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
                let _ = tokio::time::timeout(Duration::from_secs(4), client.stop_media_stream())
                    .await;
                return Err(e);
            }
            Err(_) => {
                let _ = tokio::time::timeout(Duration::from_secs(4), client.stop_media_stream())
                    .await;
                return Err("start media stream timed out".into());
            }
        }

        let store = Arc::new(Mutex::new(FrameStore::default()));
        let (key_seq_tx, key_seq_rx) = watch::channel(0u64);
        let (keyframe_tx, keyframe_rx) = mpsc::unbounded_channel();
        let receive = spawn_receiver(
            audio_udp,
            video_udp,
            ssrc,
            Arc::clone(&store),
            key_seq_tx,
            keyframe_rx,
        );
        let feed = ScreenFeed {
            store,
            key_seq_rx,
            keyframe_tx,
        };
        Ok(Self {
            client,
            receive,
            feed,
        })
    }

    pub fn feed(&self) -> ScreenFeed {
        self.feed.clone()
    }

    pub async fn stop(mut self) {
        self.receive.abort();
        let _ = tokio::time::timeout(Duration::from_secs(4), self.client.stop_media_stream()).await;
    }
}

fn spawn_receiver(
    audio: UdpSocketHandle,
    video: UdpSocketHandle,
    our_ssrc: u32,
    store: Arc<Mutex<FrameStore>>,
    key_seq_tx: watch::Sender<u64>,
    mut keyframe_rx: mpsc::UnboundedReceiver<()>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut pipe = VideoPipeline::new();
        let mut device_port = 0u16;
        let (mut media_ssrc, mut first_seq, mut last_seq) = (0u32, None::<u16>, 0u16);
        let (mut received, mut fir_seq) = (0u16, 0u8);
        let mut last_keyframe_ask = None::<Instant>;
        let mut keyframe_wanted = false;
        let start = Instant::now();
        let mut rctl = tokio::time::interval(Duration::from_millis(50));
        let mut report = tokio::time::interval(Duration::from_secs(1));

        loop {
            tokio::select! {
                r = audio.recv() => {
                    if r.is_err() {
                        return;
                    }
                }
                r = video.recv() => {
                    let Ok(dg) = r else { return };
                    if is_rtcp(&dg.data) {
                        continue;
                    }
                    let Some(p) = RtpPacket::parse(&dg.data) else { continue };
                    device_port = dg.source_port;
                    media_ssrc = p.ssrc;
                    if first_seq.is_none() {
                        first_seq = Some(p.sequence_number);
                        last_seq = p.sequence_number;
                    } else if seq_less_than(last_seq, p.sequence_number) {
                        last_seq = p.sequence_number;
                    }
                    let now = Instant::now();
                    for done in pipe.push_at(p.sequence_number, p.timestamp, p.marker, p.payload, true, now) {
                        if let Some(ts) = done.ack_ts {
                            received = received.wrapping_add(1);
                            let _ = video.send_to(device_port, build_frame_ack(our_ssrc, ts)).await;
                        }
                        if let Some(f) = done.frame {
                            let (new_key_seq, overflowed) = {
                                let mut g = store.lock().unwrap_or_else(|p| p.into_inner());
                                g.push(f, now)
                            };
                            if let Some(seq) = new_key_seq {
                                let _ = key_seq_tx.send(seq);
                            }
                            if overflowed {
                                keyframe_wanted = true;
                            }
                        }
                    }
                    if pipe.take_keyframe_wanted() {
                        store.lock().unwrap_or_else(|p| p.into_inner()).mark_gap();
                        keyframe_wanted = true;
                    }
                }
                r = keyframe_rx.recv() => {
                    if r.is_none() {
                        return;
                    }
                    keyframe_wanted = true;
                }
                _ = rctl.tick() => {
                    let now = Instant::now();
                    for done in pipe.flush_expired(now) {
                        if let Some(ts) = done.ack_ts {
                            received = received.wrapping_add(1);
                            let _ = video.send_to(device_port, build_frame_ack(our_ssrc, ts)).await;
                        }
                        if let Some(f) = done.frame {
                            let (new_key_seq, overflowed) = {
                                let mut g = store.lock().unwrap_or_else(|p| p.into_inner());
                                g.push(f, now)
                            };
                            if let Some(seq) = new_key_seq {
                                let _ = key_seq_tx.send(seq);
                            }
                            if overflowed {
                                keyframe_wanted = true;
                            }
                        }
                    }
                    if pipe.take_keyframe_wanted() {
                        store.lock().unwrap_or_else(|p| p.into_inner()).mark_gap();
                        keyframe_wanted = true;
                    }
                    if device_port != 0 {
                        let clock = (start.elapsed().as_millis() & 0xffff) as u16;
                        let rel = last_seq.wrapping_sub(first_seq.unwrap_or(last_seq));
                        let _ = video.send_to(device_port, build_rctl(our_ssrc, clock, received, rel)).await;
                    }
                }
                _ = report.tick() => {
                    if device_port != 0 {
                        let _ = video.send_to(device_port, build_liveness(our_ssrc, "forkagent-ios-bridge", &[])).await;
                    }
                }
            }

            if keyframe_wanted
                && device_port != 0
                && last_keyframe_ask.is_none_or(|t| t.elapsed() >= KEYFRAME_MIN_INTERVAL)
            {
                keyframe_wanted = false;
                last_keyframe_ask = Some(Instant::now());
                fir_seq = fir_seq.wrapping_add(1);
                let ask = build_keyframe_request(
                    our_ssrc,
                    "forkagent-ios-bridge",
                    media_ssrc,
                    &[],
                    fir_seq,
                );
                let _ = video.send_to(device_port, ask).await;
            }
        }
    })
}

#[inline]
fn seq_less_than(a: u16, b: u16) -> bool {
    let diff = b.wrapping_sub(a);
    diff != 0 && diff < 0x8000
}

struct ReorderPacket {
    timestamp: u32,
    marker: bool,
    payload: Vec<u8>,
}

struct CompletedFrame {
    frame: Option<ScreenFrame>,
    ack_ts: Option<u32>,
}

struct PendingStartupKey {
    timestamp: u32,
    ack_ts: Option<u32>,
    data: Vec<u8>,
    watched: bool,
    params: [Option<Vec<u8>>; 3],
    since: Instant,
    packets_since: usize,
    trailing: Vec<PendingTrailing>,
}

enum PendingTrailing {
    Delta(CompletedFrame),
    UnconfiguredKey {
        ack_ts: Option<u32>,
        data: Vec<u8>,
        watched: bool,
        has_own_params: bool,
    },
}

struct VideoPipeline {
    reorder: BTreeMap<u16, ReorderPacket>,
    next_seq: Option<u16>,
    startup_reorder_since: Option<Instant>,
    fu_buffer: Vec<u8>,
    fu_active: bool,
    asm: Assembler,
    skip_corrupt_ts: Option<u32>,
    keyframe_wanted: bool,
    startup_key_resolved: bool,
    pending_startup_key: Option<PendingStartupKey>,
}

impl VideoPipeline {
    fn new() -> Self {
        Self {
            reorder: BTreeMap::new(),
            next_seq: None,
            startup_reorder_since: None,
            fu_buffer: Vec::new(),
            fu_active: false,
            asm: Assembler::default(),
            skip_corrupt_ts: None,
            keyframe_wanted: false,
            startup_key_resolved: false,
            pending_startup_key: None,
        }
    }

    fn reset_fu(&mut self) {
        self.fu_active = false;
        self.fu_buffer.clear();
    }

    fn push_at(
        &mut self,
        seq: u16,
        timestamp: u32,
        marker: bool,
        payload: &[u8],
        watched: bool,
        now: Instant,
    ) -> Vec<CompletedFrame> {
        let mut out = self.flush_expired(now);
        let next = match self.next_seq {
            Some(n) => n,
            None => {
                if payload_starts_mid_picture(payload) || payload_has_sps_or_pps_without_vps(payload)
                {
                    if self.reorder.len() >= MAX_REORDER_BUFFER {
                        self.reorder.clear();
                        self.startup_reorder_since = None;
                        self.keyframe_wanted = true;
                    }
                    self.startup_reorder_since.get_or_insert(now);
                    self.reorder.entry(seq).or_insert_with(|| ReorderPacket {
                        timestamp,
                        marker,
                        payload: payload.to_vec(),
                    });
                    return out;
                }
                self.startup_reorder_since = None;
                let mut discarded_vcl = false;
                let mut dropped_payloads = Vec::new();
                self.reorder.retain(|&k, pkt| {
                    let keep = !seq_less_than(k, seq);
                    if !keep {
                        dropped_payloads.push((pkt.timestamp, std::mem::take(&mut pkt.payload)));
                    }
                    keep
                });
                for (dropped_ts, dropped) in dropped_payloads {
                    if !is_param_only_payload(&dropped) {
                        discarded_vcl = true;
                    }
                    if dropped_ts == timestamp && !self.asm.has_valid_params() {
                        self.harvest_param_sets_at(&dropped, dropped_ts);
                    }
                }
                if discarded_vcl {
                    self.keyframe_wanted = true;
                }
                self.next_seq = Some(seq);
                seq
            }
        };

        if seq_less_than(seq, next) {
            let matched_pending = if let Some(pending) = self.pending_startup_key.as_mut()
                && timestamp == pending.timestamp
            {
                collect_param_sets_into(&mut pending.params, payload);
                Some(params_complete_and_valid(&pending.params))
            } else {
                None
            };
            if !self.asm.has_valid_params() {
                self.harvest_param_sets_at(payload, timestamp);
            }
            if matched_pending == Some(true) {
                self.try_complete_pending_startup_key(watched, &mut out);
            }
            return out;
        }

        if let Some(pending) = &mut self.pending_startup_key {
            pending.packets_since += 1;
        }

        if seq == next {
            self.next_seq = Some(next.wrapping_add(1));
            self.process_ordered(timestamp, marker, payload, watched, now, &mut out);
            self.drain_in_order(watched, now, &mut out);
            self.expire_startup_if_bounded(now, &mut out);
            return out;
        }

        self.reorder.entry(seq).or_insert_with(|| ReorderPacket {
            timestamp,
            marker,
            payload: payload.to_vec(),
        });
        self.drain_in_order(watched, now, &mut out);

        if self.reorder.len() > MAX_REORDER_BUFFER
            && let Some(next) = self.next_seq
            && let Some(earliest) = self
                .reorder
                .keys()
                .copied()
                .min_by_key(|&k| k.wrapping_sub(next))
        {
            let earliest_ts = self.reorder[&earliest].timestamp;
            self.asm.abort_current();
            self.reset_fu();
            self.skip_corrupt_ts = Some(earliest_ts);
            self.keyframe_wanted = true;
            self.next_seq = Some(earliest);
            self.reorder.retain(|&k, _| !seq_less_than(k, earliest));
            self.drain_in_order(watched, now, &mut out);
        }

        self.expire_startup_if_bounded(now, &mut out);
        out
    }

    fn flush_expired(&mut self, now: Instant) -> Vec<CompletedFrame> {
        let mut out = Vec::new();
        if self.next_seq.is_none()
            && let Some(since) = self.startup_reorder_since
            && now.saturating_duration_since(since) >= STARTUP_KEY_HOLD_WINDOW
        {
            self.reorder.clear();
            self.startup_reorder_since = None;
            self.keyframe_wanted = true;
        }
        if self
            .pending_startup_key
            .as_ref()
            .is_some_and(|p| now.saturating_duration_since(p.since) >= STARTUP_KEY_HOLD_WINDOW)
        {
            self.expire_pending_startup_key(&mut out);
        }
        out
    }

    fn expire_startup_if_bounded(&mut self, now: Instant, out: &mut Vec<CompletedFrame>) {
        if self.pending_startup_key.as_ref().is_some_and(|p| {
            p.packets_since >= STARTUP_KEY_HOLD_PACKETS
                || now.saturating_duration_since(p.since) >= STARTUP_KEY_HOLD_WINDOW
        }) {
            self.expire_pending_startup_key(out);
        }
    }

    fn expire_pending_startup_key(&mut self, out: &mut Vec<CompletedFrame>) {
        let Some(pending) = self.pending_startup_key.take() else {
            return;
        };
        self.startup_key_resolved = true;
        self.keyframe_wanted = true;
        for item in pending.trailing {
            match item {
                PendingTrailing::Delta(done) => out.push(done),
                PendingTrailing::UnconfiguredKey { .. } => {
                    self.keyframe_wanted = true;
                }
            }
        }
    }

    fn try_complete_pending_startup_key(
        &mut self,
        watched_now: bool,
        out: &mut Vec<CompletedFrame>,
    ) {
        if !self
            .pending_startup_key
            .as_ref()
            .is_some_and(|p| params_complete_and_valid(&p.params))
        {
            return;
        }
        let Some(pending) = self.pending_startup_key.take() else {
            return;
        };
        if !self.asm.has_valid_params() {
            self.asm
                .merge_missing_params(&pending.params, pending.timestamp);
        }
        let Some(configured_first) = prepend_params(&pending.params, &pending.data) else {
            self.startup_key_resolved = true;
            self.keyframe_wanted = true;
            return;
        };
        if !hevc_has_parameter_sets(&configured_first) || hevc_codec(&configured_first).is_none() {
            self.startup_key_resolved = true;
            self.keyframe_wanted = true;
            return;
        }
        let frame = if pending.watched || watched_now {
            Some(ScreenFrame {
                key: true,
                data: Arc::new(configured_first),
            })
        } else {
            None
        };
        self.startup_key_resolved = true;
        out.push(CompletedFrame {
            frame,
            ack_ts: pending.ack_ts,
        });

        let mut chain_broken = false;
        for item in pending.trailing {
            match item {
                PendingTrailing::Delta(done) => {
                    if !chain_broken {
                        out.push(done);
                    }
                }
                PendingTrailing::UnconfiguredKey {
                    ack_ts,
                    data,
                    watched,
                    has_own_params,
                } => {
                    if !has_own_params
                        && let Some(configured) = prepend_params(&pending.params, &data)
                        && hevc_has_parameter_sets(&configured)
                        && hevc_codec(&configured).is_some()
                    {
                        chain_broken = false;
                        let frame = if watched || watched_now {
                            Some(ScreenFrame {
                                key: true,
                                data: Arc::new(configured),
                            })
                        } else {
                            None
                        };
                        out.push(CompletedFrame { frame, ack_ts });
                    } else {
                        chain_broken = true;
                        self.keyframe_wanted = true;
                    }
                }
            }
        }
    }

    fn drain_in_order(&mut self, watched: bool, now: Instant, out: &mut Vec<CompletedFrame>) {
        while let Some(next) = self.next_seq {
            let Some(pkt) = self.reorder.remove(&next) else {
                break;
            };
            self.next_seq = Some(next.wrapping_add(1));
            self.process_ordered(pkt.timestamp, pkt.marker, &pkt.payload, watched, now, out);
        }
    }

    fn emit_assembled(
        &mut self,
        assembled: Assembled,
        ack_ts: Option<u32>,
        now: Instant,
        out: &mut Vec<CompletedFrame>,
    ) {
        match assembled {
            Assembled::PendingStartupKey {
                timestamp,
                data,
                watched,
                params,
            } => {
                if self.pending_startup_key.is_some() {
                    self.expire_pending_startup_key(out);
                }
                self.pending_startup_key = Some(PendingStartupKey {
                    timestamp,
                    ack_ts,
                    data,
                    watched,
                    params,
                    since: now,
                    packets_since: 0,
                    trailing: Vec::new(),
                });
            }
            Assembled::UnconfiguredKey {
                data,
                watched,
                has_own_params,
            } => {
                if let Some(pending) = &mut self.pending_startup_key {
                    pending.trailing.push(PendingTrailing::UnconfiguredKey {
                        ack_ts,
                        data,
                        watched,
                        has_own_params,
                    });
                } else {
                    self.keyframe_wanted = true;
                }
            }
            Assembled::Ready { frame, key } => {
                if key {
                    self.startup_key_resolved = true;
                    self.pending_startup_key = None;
                    out.push(CompletedFrame { frame, ack_ts });
                } else if let Some(pending) = &mut self.pending_startup_key {
                    pending
                        .trailing
                        .push(PendingTrailing::Delta(CompletedFrame { frame, ack_ts }));
                } else {
                    out.push(CompletedFrame { frame, ack_ts });
                }
            }
        }
    }

    fn process_ordered(
        &mut self,
        timestamp: u32,
        marker: bool,
        payload: &[u8],
        watched: bool,
        now: Instant,
        out: &mut Vec<CompletedFrame>,
    ) {
        if let Some(corrupt_ts) = self.skip_corrupt_ts {
            if timestamp == corrupt_ts {
                return;
            }
            self.skip_corrupt_ts = None;
        }

        if self.asm.timestamp.is_some_and(|t| t != timestamp) {
            self.reset_fu();
            let hold_startup = !self.startup_key_resolved && self.pending_startup_key.is_none();
            let queue_unconfigured = self.pending_startup_key.is_some();
            if let Some(a) = self.asm.new_timestamp_for_pipeline(
                timestamp,
                watched,
                hold_startup,
                queue_unconfigured,
            ) {
                self.emit_assembled(a, None, now, out);
            }
        } else {
            self.asm.timestamp = Some(timestamp);
        }

        if !self.depacketize(timestamp, payload) {
            return;
        }
        if let Some(pending) = self.pending_startup_key.as_mut()
            && timestamp == pending.timestamp
            && is_param_only_payload(payload)
        {
            collect_param_sets_into(&mut pending.params, payload);
            if params_complete_and_valid(&pending.params) {
                self.try_complete_pending_startup_key(watched, out);
            }
        }

        if marker {
            if self.fu_active {
                self.reset_fu();
                self.asm.abort_current();
                self.keyframe_wanted = true;
            } else {
                let hold_startup = !self.startup_key_resolved && self.pending_startup_key.is_none();
                let queue_unconfigured = self.pending_startup_key.is_some();
                if let Some(a) = self.asm.complete_for_pipeline(
                    watched,
                    hold_startup,
                    queue_unconfigured,
                ) {
                    self.emit_assembled(a, Some(timestamp), now, out);
                }
            }
        }
        if self.asm.take_dropped() || self.asm.take_keyframe_needed() {
            self.keyframe_wanted = true;
        }
    }

    fn harvest_param_sets_at(&mut self, payload: &[u8], timestamp: u32) {
        if payload.len() < HEVC_NAL_HEADER_LEN {
            return;
        }
        match (payload[0] >> 1) & 0x3f {
            32..=34 => self.asm.record_param_nal_at(payload, timestamp),
            NAL_TYPE_AP => {
                for nal in ap_nals(payload).map_while(std::result::Result::ok) {
                    self.asm.record_param_nal_at(nal, timestamp);
                }
            }
            _ => {}
        }
    }

    fn depacketize(&mut self, timestamp: u32, payload: &[u8]) -> bool {
        if payload.len() < HEVC_NAL_HEADER_LEN {
            return true;
        }
        let ntype = (payload[0] >> 1) & 0x3f;
        match ntype {
            NAL_TYPE_AP => {
                self.reset_fu();
                for nal in ap_nals(payload).map_while(std::result::Result::ok) {
                    self.asm.push_nal(nal);
                }
            }
            NAL_TYPE_FU => {
                if payload.len() < HEVC_NAL_HEADER_LEN + 1 {
                    return true;
                }
                let fu_header = payload[2];
                let start = fu_header & 0x80 != 0;
                let end = fu_header & 0x40 != 0;
                let fu_type = fu_header & 0x3f;
                let frag = &payload[3..];
                if start {
                    let b0 = (payload[0] & 0x81) | (fu_type << 1);
                    let b1 = payload[1];
                    self.fu_buffer.clear();
                    self.fu_buffer.push(b0);
                    self.fu_buffer.push(b1);
                    self.fu_buffer.extend_from_slice(frag);
                    self.fu_active = true;
                } else if self.fu_active {
                    if self.fu_buffer.len() + frag.len() > MAX_FRAME_BYTES {
                        self.reset_fu();
                        self.asm.mark_overflow();
                        self.keyframe_wanted = true;
                        return true;
                    }
                    self.fu_buffer.extend_from_slice(frag);
                } else {
                    self.asm.abort_current();
                    self.skip_corrupt_ts = Some(timestamp);
                    self.keyframe_wanted = true;
                    return false;
                }
                if end && self.fu_active {
                    self.fu_active = false;
                    self.asm.push_nal(&self.fu_buffer);
                    self.fu_buffer.clear();
                }
            }
            _ => {
                self.reset_fu();
                self.asm.push_nal(payload);
            }
        }
        true
    }

    fn take_keyframe_wanted(&mut self) -> bool {
        std::mem::take(&mut self.keyframe_wanted)
    }
}

fn record_param_into(params: &mut [Option<Vec<u8>>; 3], raw_nal: &[u8]) -> Option<usize> {
    let t = raw_nal.first().map(|b| (b >> 1) & 0x3f)?;
    if !(32..=34).contains(&t) {
        return None;
    }
    let idx = usize::from(t - 32);
    let slot = &mut params[idx];
    if slot.as_deref().and_then(|s| s.strip_prefix(&[0, 0, 0, 1])) != Some(raw_nal) {
        let mut annexb = Vec::with_capacity(4 + raw_nal.len());
        annexb.extend_from_slice(&[0, 0, 0, 1]);
        annexb.extend_from_slice(raw_nal);
        *slot = Some(annexb);
    }
    Some(idx)
}

struct ApNals<'a> {
    payload: &'a [u8],
    off: usize,
}

impl<'a> Iterator for ApNals<'a> {
    type Item = std::result::Result<&'a [u8], ()>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.off + 2 > self.payload.len() {
            return None;
        }
        let size = u16::from_be_bytes([self.payload[self.off], self.payload[self.off + 1]]) as usize;
        self.off += 2;
        match self
            .off
            .checked_add(size)
            .and_then(|end| self.payload.get(self.off..end))
        {
            Some(nal) => {
                self.off += size;
                Some(Ok(nal))
            }
            None => {
                self.off = self.payload.len();
                Some(Err(()))
            }
        }
    }
}

fn ap_nals(payload: &[u8]) -> ApNals<'_> {
    ApNals {
        payload,
        off: HEVC_NAL_HEADER_LEN,
    }
}

fn collect_param_sets_into(params: &mut [Option<Vec<u8>>; 3], payload: &[u8]) {
    if payload.len() < HEVC_NAL_HEADER_LEN {
        return;
    }
    match (payload[0] >> 1) & 0x3f {
        32..=34 => {
            let _ = record_param_into(params, payload);
        }
        NAL_TYPE_AP => {
            for nal in ap_nals(payload).map_while(std::result::Result::ok) {
                let _ = record_param_into(params, nal);
            }
        }
        _ => {}
    }
}

fn params_complete_and_valid(params: &[Option<Vec<u8>>; 3]) -> bool {
    params.iter().all(Option::is_some)
        && params[1]
            .as_deref()
            .is_some_and(|sps| hevc_codec(sps).is_some())
}

fn prepend_params(params: &[Option<Vec<u8>>; 3], raw_data: &[u8]) -> Option<Vec<u8>> {
    if !params_complete_and_valid(params) {
        return None;
    }
    let mut v: Vec<u8> = params.iter().flatten().flatten().copied().collect();
    v.extend(
        nal_units(raw_data)
            .into_iter()
            .filter(|n| !matches!(nal_type(n), Some(32..=34)))
            .flat_map(|n| n.iter().copied()),
    );
    Some(v)
}

#[derive(Default)]
struct Assembler {
    current: Vec<u8>,
    timestamp: Option<u32>,
    params: [Option<Vec<u8>>; 3],
    param_ts: [Option<u32>; 3],
    overflow: bool,
    dropped: bool,
    need_keyframe: bool,
}

enum Assembled {
    Ready {
        frame: Option<ScreenFrame>,
        key: bool,
    },
    PendingStartupKey {
        timestamp: u32,
        data: Vec<u8>,
        watched: bool,
        params: [Option<Vec<u8>>; 3],
    },
    UnconfiguredKey {
        data: Vec<u8>,
        watched: bool,
        has_own_params: bool,
    },
}

impl Assembler {
    fn has_valid_params(&self) -> bool {
        params_complete_and_valid(&self.params)
    }

    fn merge_missing_params(&mut self, src: &[Option<Vec<u8>>; 3], timestamp: u32) {
        for (idx, item) in src.iter().enumerate() {
            if self.params[idx].is_none()
                && let Some(p) = item
            {
                self.params[idx] = Some(p.clone());
                self.param_ts[idx] = Some(timestamp);
            }
        }
    }

    fn record_param_nal_at(&mut self, raw_nal: &[u8], timestamp: u32) {
        if let Some(idx) = record_param_into(&mut self.params, raw_nal) {
            self.param_ts[idx] = Some(timestamp);
        }
    }

    fn new_timestamp_for_pipeline(
        &mut self,
        ts: u32,
        watched: bool,
        hold_incomplete_key: bool,
        queue_unconfigured_key: bool,
    ) -> Option<Assembled> {
        let done = if self.timestamp.is_some_and(|t| t != ts) {
            self.complete_for_pipeline(watched, hold_incomplete_key, queue_unconfigured_key)
        } else {
            None
        };
        self.timestamp = Some(ts);
        done
    }

    fn push_nal(&mut self, nal: &[u8]) {
        if nal.len() < HEVC_NAL_HEADER_LEN || self.overflow {
            return;
        }
        if let Some(ts) = self.timestamp {
            self.record_param_nal_at(nal, ts);
        } else {
            let _ = record_param_into(&mut self.params, nal);
        }
        if self.current.len() + 4 + nal.len() > MAX_FRAME_BYTES {
            self.mark_overflow();
            return;
        }
        self.current.extend_from_slice(&[0, 0, 0, 1]);
        self.current.extend_from_slice(nal);
    }

    fn mark_overflow(&mut self) {
        self.current.clear();
        self.overflow = true;
        self.dropped = true;
    }

    fn abort_current(&mut self) {
        let ts = self.timestamp;
        for n in nal_units(&self.current) {
            if let Some(t @ 32..=34) = nal_type(n) {
                let idx = usize::from(t - 32);
                let slot = &mut self.params[idx];
                if slot.as_deref() != Some(n) {
                    *slot = Some(n.to_vec());
                }
                if let Some(ts) = ts {
                    self.param_ts[idx] = Some(ts);
                }
            }
        }
        self.current.clear();
        self.overflow = false;
        self.timestamp = None;
    }

    fn take_dropped(&mut self) -> bool {
        std::mem::take(&mut self.dropped)
    }

    fn take_keyframe_needed(&mut self) -> bool {
        std::mem::take(&mut self.need_keyframe)
    }

    fn complete_for_pipeline(
        &mut self,
        watched: bool,
        hold_startup: bool,
        queue_unconfigured: bool,
    ) -> Option<Assembled> {
        if std::mem::take(&mut self.overflow) {
            self.current.clear();
            return None;
        }
        let frame_ts = self.timestamp;
        let mut key = false;
        let mut has = [false; 3];
        let mut frame_params: [Option<Vec<u8>>; 3] = Default::default();
        let mut vcl = false;
        let mut has_first_slice = false;

        for n in nal_units(&self.current) {
            match nal_type(n) {
                Some(t @ 32..=34) => {
                    let idx = usize::from(t - 32);
                    has[idx] = true;
                    frame_params[idx] = Some(n.to_vec());
                    let slot = &mut self.params[idx];
                    if slot.as_deref() != Some(n) {
                        *slot = Some(n.to_vec());
                    }
                    if let Some(ts) = frame_ts {
                        self.param_ts[idx] = Some(ts);
                    }
                }
                Some(t) if t <= 31 => {
                    if !vcl {
                        has_first_slice = is_first_slice_nal(n);
                    }
                    vcl = true;
                    key |= (16..=23).contains(&t);
                }
                _ => {}
            }
        }

        if !vcl {
            self.current.clear();
            return None;
        }
        if !has_first_slice {
            self.current.clear();
            self.dropped = true;
            return None;
        }

        if key {
            let own_complete = has == [true; 3] && params_complete_and_valid(&frame_params);
            let cache_complete = self.has_valid_params();
            if !own_complete && !cache_complete {
                let has_own_params = has.iter().any(|&b| b);
                if hold_startup {
                    let mut params = frame_params;
                    if let Some(ts) = frame_ts {
                        for (idx, dst) in params.iter_mut().enumerate() {
                            if dst.is_none() && self.param_ts[idx] == Some(ts) {
                                *dst = self.params[idx].clone();
                            }
                        }
                    }
                    let data = std::mem::take(&mut self.current);
                    return Some(Assembled::PendingStartupKey {
                        timestamp: frame_ts.unwrap_or(0),
                        data,
                        watched,
                        params,
                    });
                }
                if queue_unconfigured {
                    let data = std::mem::take(&mut self.current);
                    return Some(Assembled::UnconfiguredKey {
                        data,
                        watched,
                        has_own_params,
                    });
                }
                self.current.clear();
                self.need_keyframe = true;
                return None;
            }
            if !watched {
                self.current.clear();
                return Some(Assembled::Ready {
                    frame: None,
                    key: true,
                });
            }
            let data = std::mem::take(&mut self.current);
            let data = if has == [true; 3] {
                if !hevc_has_parameter_sets(&data) || hevc_codec(&data).is_none() {
                    self.need_keyframe = true;
                    return None;
                }
                data
            } else if let Some(prepended) = prepend_params(&self.params, &data) {
                prepended
            } else {
                self.need_keyframe = true;
                return None;
            };
            return Some(Assembled::Ready {
                frame: Some(ScreenFrame {
                    key: true,
                    data: Arc::new(data),
                }),
                key: true,
            });
        }

        if !watched {
            self.current.clear();
            return Some(Assembled::Ready {
                frame: None,
                key: false,
            });
        }
        let data = std::mem::take(&mut self.current);
        Some(Assembled::Ready {
            frame: Some(ScreenFrame {
                key: false,
                data: Arc::new(data),
            }),
            key: false,
        })
    }
}

pub(crate) fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(if i > 0 && data[i - 1] == 0 { i - 1 } else { i });
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(k, &s)| &data[s..starts.get(k + 1).copied().unwrap_or(data.len())])
        .collect()
}

fn nal_body(nal: &[u8]) -> Option<&[u8]> {
    if nal.starts_with(&[0, 0, 0, 1]) {
        Some(&nal[4..])
    } else {
        nal.strip_prefix(&[0, 0, 1])
    }
}

fn nal_type(nal: &[u8]) -> Option<u8> {
    nal_body(nal)?.first().map(|b| (b >> 1) & 0x3f)
}

#[inline]
fn raw_vcl_is_first_slice(nal: &[u8]) -> bool {
    nal.get(2).is_some_and(|&b| b & 0x80 != 0)
}

fn is_first_slice_nal(nal: &[u8]) -> bool {
    nal_body(nal).is_some_and(raw_vcl_is_first_slice)
}

fn payload_starts_mid_picture(payload: &[u8]) -> bool {
    if payload.len() < HEVC_NAL_HEADER_LEN {
        return false;
    }
    match (payload[0] >> 1) & 0x3f {
        NAL_TYPE_FU => {
            if payload.len() < HEVC_NAL_HEADER_LEN + 1 {
                return true;
            }
            let fu_header = payload[2];
            if fu_header & 0x80 == 0 {
                return true;
            }
            let fu_type = fu_header & 0x3f;
            fu_type <= 31 && payload.get(3).is_some_and(|&b| b & 0x80 == 0)
        }
        NAL_TYPE_AP => {
            for nal in ap_nals(payload).map_while(std::result::Result::ok) {
                if nal.len() >= HEVC_NAL_HEADER_LEN {
                    let t = (nal[0] >> 1) & 0x3f;
                    if t <= 31 {
                        return !raw_vcl_is_first_slice(nal);
                    }
                }
            }
            false
        }
        t if t <= 31 => !raw_vcl_is_first_slice(payload),
        _ => false,
    }
}

fn payload_has_sps_or_pps_without_vps(payload: &[u8]) -> bool {
    if payload.len() < HEVC_NAL_HEADER_LEN {
        return false;
    }
    match (payload[0] >> 1) & 0x3f {
        33 | 34 => true,
        NAL_TYPE_AP => {
            let mut has_vps = false;
            let mut has_sps_or_pps = false;
            for nal in ap_nals(payload).map_while(std::result::Result::ok) {
                if nal.len() >= HEVC_NAL_HEADER_LEN {
                    match (nal[0] >> 1) & 0x3f {
                        32 => has_vps = true,
                        33 | 34 => has_sps_or_pps = true,
                        _ => {}
                    }
                }
            }
            has_sps_or_pps && !has_vps
        }
        _ => false,
    }
}

fn is_param_only_payload(payload: &[u8]) -> bool {
    if payload.len() < HEVC_NAL_HEADER_LEN {
        return false;
    }
    match (payload[0] >> 1) & 0x3f {
        32..=34 => true,
        NAL_TYPE_AP => {
            let mut count = 0usize;
            for item in ap_nals(payload) {
                let Ok(nal) = item else { return false };
                if nal.len() < HEVC_NAL_HEADER_LEN {
                    return false;
                }
                let t = (nal[0] >> 1) & 0x3f;
                if !(32..=34).contains(&t) {
                    return false;
                }
                count += 1;
            }
            count > 0
        }
        _ => false,
    }
}

pub fn hevc_has_parameter_sets(frame: &[u8]) -> bool {
    let mut has = [false; 3];
    for n in nal_units(frame) {
        if let Some(t @ 32..=34) = nal_type(n) {
            has[usize::from(t - 32)] = true;
        }
    }
    has == [true; 3]
}

pub fn hevc_codec(frame: &[u8]) -> Option<String> {
    let sps = nal_units(frame)
        .into_iter()
        .find(|n| nal_type(n) == Some(33))?;
    let body = if sps.starts_with(&[0, 0, 0, 1]) {
        &sps[4..]
    } else {
        &sps[3..]
    };
    let mut raw = Vec::with_capacity(body.len());
    let mut zeros = 0;
    for &b in body.get(2..)? {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        raw.push(b);
    }
    let ptl = raw.get(1..13)?;
    let (space, tier, profile) = (ptl[0] >> 6, (ptl[0] >> 5) & 1, ptl[0] & 0x1f);
    let compat = u32::from_be_bytes(ptl[1..5].try_into().ok()?).reverse_bits();
    let constraints: Vec<String> = {
        let c = &ptl[5..11];
        let last = c.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
        c[..last].iter().map(|b| format!("{b:X}")).collect()
    };
    let space = ["", "A", "B", "C"][usize::from(space)];
    let mut s = format!(
        "hvc1.{space}{profile}.{compat:X}.{}{}",
        if tier == 1 { 'H' } else { 'L' },
        ptl[11]
    );
    for c in constraints {
        s.push('.');
        s.push_str(&c);
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_sps_nal() -> Vec<u8> {
        vec![
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xB0, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x96, 0xA0, 0x02,
        ]
    }

    #[test]
    fn parses_ios_hevc_sps_codec_string() {
        let mut annexb = vec![0, 0, 0, 1];
        annexb.extend_from_slice(&valid_sps_nal());
        assert_eq!(hevc_codec(&annexb).as_deref(), Some("hvc1.1.6.L150.B0"));
    }

    #[test]
    fn pipeline_prepends_cached_params_to_requested_keyframe() {
        let mut pipe = VideoPipeline::new();
        let now = Instant::now();
        let vps = [0x40u8, 0x01, 0x0c, 0x01];
        let sps = valid_sps_nal();
        let pps = [0x44u8, 0x01, 0xc1, 0x72];
        // IDR with first_slice_segment_in_pic_flag = 1 (byte 2 = 0x80)
        let idr = [0x26u8, 0x01, 0x80, 0xaa, 0xbb];

        assert!(pipe.push_at(1, 100, false, &vps, true, now).is_empty());
        assert!(pipe.push_at(2, 100, false, &sps, true, now).is_empty());
        assert!(pipe.push_at(3, 100, false, &pps, true, now).is_empty());
        let first = pipe.push_at(4, 100, true, &idr, true, now);
        assert_eq!(first.len(), 1);
        let f1 = first[0].frame.as_ref().unwrap();
        assert!(f1.key);
        assert!(hevc_has_parameter_sets(&f1.data));

        // Follow-up requested IDR without VPS/SPS/PPS must receive cached parameter sets.
        let second = pipe.push_at(5, 200, true, &idr, true, now);
        assert_eq!(second.len(), 1);
        let f2 = second[0].frame.as_ref().unwrap();
        assert!(f2.key);
        assert!(hevc_has_parameter_sets(&f2.data));
        assert_eq!(hevc_codec(&f2.data).as_deref(), Some("hvc1.1.6.L150.B0"));
    }

    #[test]
    fn frame_store_drops_deltas_after_gap_until_next_keyframe() {
        let mut store = FrameStore::default();
        let now = Instant::now();
        let (kseq, over) = store.push(
            ScreenFrame {
                key: true,
                data: Arc::new(vec![1, 2, 3]),
            },
            now,
        );
        assert_eq!(kseq, Some(1));
        assert!(!over);
        let _ = store.push(
            ScreenFrame {
                key: false,
                data: Arc::new(vec![4, 5]),
            },
            now,
        );
        assert_eq!(store.snapshot().unwrap().frames.len(), 2);

        store.mark_gap();
        let _ = store.push(
            ScreenFrame {
                key: false,
                data: Arc::new(vec![6, 7]),
            },
            now,
        );
        // After a gap, snapshot only returns the clean keyframe, never broken deltas.
        assert_eq!(store.snapshot().unwrap().frames.len(), 1);
    }
}
