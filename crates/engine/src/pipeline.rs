//! Video pipeline: WGC capture → constant-rate ticker → GPU NV12 conversion → hardware
//! encoder → replay ring. Timestamps are absolute QPC time (hns), so audio captured on the
//! same clock lines up without any offset bookkeeping.
//!
//! The encoder is nearly all of the engine's GPU time, so ticks whose picture hasn't
//! changed are not encoded (the previous frame simply lasts longer in the file), apart
//! from a low-rate heartbeat and the half-second keyframes.

use crate::capture::{BlankProbe, LatestFrame, MonitorCapture};
use crate::clock::{self, HNS_PER_SEC};
use crate::convert::{Converter, output_size};
use crate::d3d::{self, Gpu, Sendable};
use crate::encoder::{EncodeJob, EncoderConfig, VideoEncoder};
use crate::ring::{Packet, PacketRing};
use anyhow::{Context, Result};
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::thread::JoinHandle;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer, TIMER_ALL_ACCESS,
    WaitForSingleObject,
};

const NV12_POOL: usize = 8;
/// While the picture doesn't change, a frame is still encoded this often.
const IDLE_FRAME_HNS: i64 = HNS_PER_SEC / 4;
/// Longest time between keyframes, so clips still start within ±0.25 s of the request
/// when frames are sparse. Matches the GOP length at full rate.
const KEYFRAME_HNS: i64 = HNS_PER_SEC / 2;
const MAX_REPLAY_BYTES: usize = 1536 << 20;
/// A capture that has been completely black this long gets a fresh WGC session.
const BLANK_REOPEN_AFTER_HNS: i64 = 3 * HNS_PER_SEC;
/// Longest wait between reopen attempts while the screen stays black (e.g. it really is).
const BLANK_REOPEN_MAX_BACKOFF_HNS: i64 = 60 * HNS_PER_SEC;

#[derive(Clone, Debug)]
pub struct VideoConfig {
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// 0 = native resolution.
    pub target_height: u32,
    pub cursor: bool,
    pub replay_seconds: u32,
}

#[derive(Default)]
pub struct Stats {
    pub ticks: AtomicU64,
    pub dropped: AtomicU64,
    pub encoded: AtomicU64,
    pub captured: AtomicU64,
    /// Ticks not encoded because the picture hadn't changed.
    pub skipped: AtomicU64,
}

pub struct Shared {
    pub ring: Mutex<PacketRing>,
    /// Latest SPS/PPS seen on a keyframe.
    pub params: Mutex<Option<(Vec<u8>, Vec<u8>)>>,
    pub stats: Stats,
    pub failed: AtomicBool,
    /// QPC time (hns) since which every sampled frame was blank; 0 while the picture is fine.
    pub blank_since: AtomicI64,
    /// End of the newest tick skipped as unchanged: the newest frame is still on screen up
    /// to here.
    pub unchanged_until: AtomicI64,
}

pub struct VideoSnapshot {
    pub packets: Vec<Packet>,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

pub struct VideoPipeline {
    pub gpu: Gpu,
    pub encoder_name: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    ticker: Option<JoinHandle<()>>,
    encoder: Option<VideoEncoder>,
    capture: Option<MonitorCapture>,
    blank_reopens: u32,
    last_reopen_hns: i64,
}

impl VideoPipeline {
    pub fn start(monitor: Option<HMONITOR>, cfg: &VideoConfig) -> Result<Self> {
        let monitor = monitor.unwrap_or_else(d3d::primary_monitor);
        let gpu = d3d::create_for_monitor(monitor)?;
        let fps = cfg.fps.clamp(10, 240);
        let capture = MonitorCapture::start(&gpu, monitor, cfg.cursor, fps).context("start screen capture")?;
        let (out_w, out_h) = output_size(capture.width, capture.height, cfg.target_height);

        let src_tex = capture.latest.lock().0.tex.clone();
        let converter = Converter::new(
            &gpu,
            &src_tex,
            capture.width,
            capture.height,
            out_w,
            out_h,
            fps,
            NV12_POOL,
        )?;

        let shared = Arc::new(Shared {
            ring: Mutex::new(PacketRing::video(
                cfg.replay_seconds as i64 * HNS_PER_SEC,
                MAX_REPLAY_BYTES,
            )),
            params: Mutex::new(None),
            stats: Stats::default(),
            failed: AtomicBool::new(false),
            blank_since: AtomicI64::new(0),
            unchanged_until: AtomicI64::new(0),
        });

        // Bounded so a stalled encoder drops frames instead of overwriting textures it still reads.
        let (tx, rx) = crossbeam_channel::bounded::<EncodeJob>(NV12_POOL / 2 - 1);
        let enc_cfg = EncoderConfig {
            width: out_w,
            height: out_h,
            fps,
            bitrate_kbps: cfg.bitrate_kbps,
            // Half-second GOPs: clip lengths land within ±0.25 s of the request, and the
            // editor can cut on keyframes at a fine enough step without re-encoding.
            gop_frames: (fps / 2).max(1),
            favor_speed: true,
        };
        let on_frame_shared = shared.clone();
        let on_error_shared = shared.clone();
        let encoder = VideoEncoder::start(
            &gpu.device,
            gpu.luid,
            gpu.adapter_name.clone(),
            enc_cfg,
            rx,
            move |frame| {
                let s = &on_frame_shared;
                s.stats.encoded.fetch_add(1, Ordering::Relaxed);
                if let (Some(sps), Some(pps)) = (&frame.au.sps, &frame.au.pps) {
                    *s.params.lock() = Some((sps.clone(), pps.clone()));
                }
                if frame.au.avcc.is_empty() {
                    return;
                }
                s.ring.lock().push(Packet {
                    pts: frame.pts,
                    duration: frame.duration,
                    key: frame.au.idr,
                    data: Arc::from(frame.au.avcc),
                });
            },
            move |_| on_error_shared.failed.store(true, Ordering::SeqCst),
        )?;
        // Skipping frames needs keyframes placed by time; without them, encode every tick.
        let skip_unchanged = encoder.forces_keyframes;
        if !skip_unchanged {
            tracing::warn!(encoder = %encoder.name, "encoder can't force keyframes; encoding every frame");
        }

        let stop = Arc::new(AtomicBool::new(false));
        let ticker = {
            let stop = stop.clone();
            let shared = shared.clone();
            let latest = capture.latest.clone();
            let converter = Sendable(converter);
            let probe = Sendable((
                BlankProbe::new(&gpu, capture.width, capture.height)?,
                gpu.context.clone(),
            ));
            std::thread::Builder::new().name("video-ticker".into()).spawn(move || {
                let converter = converter;
                let mut probe = probe;
                let (probe, ctx) = &mut probe.0;
                let cfg = TickerConfig {
                    fps,
                    gop_frames: enc_cfg.gop_frames,
                    skip_unchanged,
                };
                if let Err(e) = run_ticker(&stop, &shared, &latest, &converter.0, probe, ctx, cfg, tx) {
                    tracing::error!("video ticker failed: {e:#}");
                    shared.failed.store(true, Ordering::SeqCst);
                }
            })?
        };

        tracing::info!(adapter = %gpu.adapter_name, encoder = %encoder.name, out_w, out_h, fps, "video pipeline running");
        Ok(Self {
            gpu,
            encoder_name: encoder.name.clone(),
            width: out_w,
            height: out_h,
            fps,
            shared,
            stop,
            ticker: Some(ticker),
            encoder: Some(encoder),
            capture: Some(capture),
            blank_reopens: 0,
            last_reopen_hns: 0,
        })
    }

    pub fn snapshot(&self, seconds: u32) -> Option<VideoSnapshot> {
        let (sps, pps) = self.shared.params.lock().clone()?;
        let mut packets = self.shared.ring.lock().video_snapshot(seconds as i64 * HNS_PER_SEC);
        let last = packets.last_mut()?;
        // The screen hasn't changed since the newest frame: it lasts up to the newest tick.
        let unchanged_until = self.shared.unchanged_until.load(Ordering::Relaxed);
        last.duration = last.duration.max(unchanged_until - last.pts);
        Some(VideoSnapshot {
            packets,
            sps,
            pps,
            width: self.width,
            height: self.height,
            fps: self.fps,
        })
    }

    pub fn failed(&self) -> bool {
        self.shared.failed.load(Ordering::SeqCst)
    }

    pub fn source_changed(&self) -> bool {
        self.capture
            .as_ref()
            .is_some_and(|c| c.size_changed.load(Ordering::SeqCst))
    }

    /// A WGC session can get stuck handing out black frames (only the cursor is drawn) and
    /// never recover on its own. Swap in a fresh session once the picture has been black
    /// for a few seconds, backing off while it stays black: the screen may really be black.
    pub fn recover_blank_capture(&mut self) {
        let since = self.shared.blank_since.load(Ordering::Relaxed);
        if since == 0 {
            self.blank_reopens = 0;
            return;
        }
        let Some(capture) = self.capture.as_mut() else { return };
        let now = clock::now_hns();
        let wait = (BLANK_REOPEN_AFTER_HNS << self.blank_reopens.min(5)).min(BLANK_REOPEN_MAX_BACKOFF_HNS);
        if now - since.max(self.last_reopen_hns) < wait {
            return;
        }
        self.blank_reopens += 1;
        self.last_reopen_hns = now;
        tracing::warn!(
            blank_secs = (now - since) / HNS_PER_SEC,
            attempt = self.blank_reopens,
            "capture is completely black; reopening the capture session"
        );
        if let Err(e) = capture.reopen(&self.gpu) {
            tracing::error!("reopen capture session failed: {e:#}");
            self.shared.failed.store(true, Ordering::SeqCst);
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.ticker.take() {
            let _ = t.join(); // drops the job sender → encoder drains
        }
        if let Some(mut e) = self.encoder.take() {
            e.join();
        }
        self.capture.take();
    }
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        self.stop();
    }
}

struct TickerConfig {
    fps: u32,
    gop_frames: u32,
    /// Don't encode ticks whose picture is unchanged (needs forced keyframes).
    skip_unchanged: bool,
}

#[allow(clippy::too_many_arguments)]
fn run_ticker(
    stop: &AtomicBool,
    shared: &Shared,
    latest: &Mutex<Sendable<LatestFrame>>,
    converter: &Converter,
    probe: &mut BlankProbe,
    ctx: &ID3D11DeviceContext,
    cfg: TickerConfig,
    tx: crossbeam_channel::Sender<EncodeJob>,
) -> Result<()> {
    let timer = PreciseTimer::new()?;
    let fps = cfg.fps as i64;
    let t0 = clock::now_hns();
    let frame_time = |k: i64| t0 + k * HNS_PER_SEC / fps;
    let mut k: i64 = -1;
    let mut slot = 0usize;
    // Pool slot holding the newest converted picture. A tick with no new capture (static
    // screen, game below the recording rate) reuses it instead of converting the same
    // picture again, and is skipped altogether unless a heartbeat or keyframe is due.
    let mut newest: Option<usize> = None;
    // Last frame handed to the encoder, and the last keyframe asked for (or expected from
    // the GOP length), to place keyframes by time once frames are sparse.
    let mut last_sent: Option<i64> = None;
    let mut last_key = i64::MIN / 2;
    let mut since_key = 0u32;
    while !stop.load(Ordering::Relaxed) {
        timer.sleep_until(frame_time(k + 1));
        let target = (clock::now_hns() - t0) * fps / HNS_PER_SEC;
        if target <= k {
            continue;
        }
        if target > k + 1 {
            shared
                .stats
                .dropped
                .fetch_add((target - k - 1) as u64, Ordering::Relaxed);
        }
        k = target;
        shared.stats.ticks.fetch_add(1, Ordering::Relaxed);
        let pts = frame_time(k);
        let src = {
            let mut l = latest.lock();
            if l.0.frames == 0 {
                continue; // nothing captured yet; don't encode black
            }
            shared.stats.captured.store(l.0.frames, Ordering::Relaxed);
            let fresh = l.0.update(ctx);
            let src = match newest {
                Some(s) if !fresh => {
                    let due = last_sent.is_none_or(|t| pts - t >= IDLE_FRAME_HNS) || pts - last_key >= KEYFRAME_HNS;
                    (!cfg.skip_unchanged || due).then_some(s)
                }
                _ => {
                    converter.convert(slot)?;
                    newest = Some(slot);
                    Some(slot)
                }
            };
            // Once a second: check the previous sample, queue the next.
            if k % fps == 0 {
                match probe.poll(ctx) {
                    Some(true) => {
                        let _ =
                            shared
                                .blank_since
                                .compare_exchange(0, frame_time(k), Ordering::Relaxed, Ordering::Relaxed);
                    }
                    Some(false) => shared.blank_since.store(0, Ordering::Relaxed),
                    None => {}
                }
                probe.sample(ctx, &l.0.tex);
            }
            src
        };
        let Some(src) = src else {
            shared.stats.skipped.fetch_add(1, Ordering::Relaxed);
            shared.unchanged_until.store(frame_time(k + 1), Ordering::Relaxed);
            continue;
        };
        // At full rate the GOP length places keyframes every half second; once frames are
        // sparse, time does. The counter mirrors the encoder's so the two don't double up.
        let keyframe = cfg.skip_unchanged && since_key + 1 < cfg.gop_frames && pts - last_key >= KEYFRAME_HNS;
        let job = EncodeJob {
            texture: Sendable(converter.texture(src).clone()),
            pts,
            duration: frame_time(k + 1) - pts,
            keyframe,
        };
        match tx.try_send(job) {
            Ok(()) => {
                // A slot is rewritten only after the rest of the pool has been sent since.
                if src == slot {
                    slot = (slot + 1) % converter.pool_len();
                }
                last_sent = Some(pts);
                since_key += 1;
                if keyframe || since_key >= cfg.gop_frames || last_key < 0 {
                    last_key = pts;
                    since_key = 0;
                }
            }
            Err(crossbeam_channel::TrySendError::Full(_)) => {
                shared.stats.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => break,
        }
    }
    Ok(())
}

/// Sub-millisecond sleeps without raising the global timer resolution.
pub struct PreciseTimer(HANDLE);
unsafe impl Send for PreciseTimer {}

impl PreciseTimer {
    pub fn new() -> Result<Self> {
        let h =
            unsafe { CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0) }
                .context("CreateWaitableTimerExW")?;
        Ok(Self(h))
    }

    pub fn sleep_until(&self, deadline_hns: i64) {
        let wait = deadline_hns - clock::now_hns();
        if wait <= 0 {
            return;
        }
        let due = -wait; // negative = relative, in hns
        unsafe {
            if SetWaitableTimer(self.0, &due, 0, None, None, false).is_ok() {
                WaitForSingleObject(self.0, INFINITE);
            } else {
                std::thread::sleep(std::time::Duration::from_nanos(wait as u64 * 100));
            }
        }
    }
}

impl Drop for PreciseTimer {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
