//! V0.21 bounded desktop capture and negotiated AVC encoding on one worker.
//! DXGI is preferred for unrotated displays; compatibility capture is retained.
use crate::protocol;
use std::{
    sync::{atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering}, Arc},
    thread,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

pub type Frame = (u8, Vec<u8>);

#[derive(Default)]
pub struct VideoStats {
    pub capture_backend: AtomicU32, // 0 unknown, 1 compatibility, 2 DXGI
    pub fresh_frames: AtomicU64,
    pub reused_frames: AtomicU64,
    pub resize_cache_hits: AtomicU64,
    pub yuv_cache_hits: AtomicU64,
    pub capture: Timing,
    pub encode: Timing,
    pub stages: EncodeStages,
    pub send: Timing,
    pub queue_wait: Timing,
    pub queue_drops: AtomicU64,
    // Actual worker iterations and work duration; not delivered video FPS.
    pub frame_work: Timing,
    pub frame_budget_misses: AtomicU64,
    pub capture_backpressure_skips: AtomicU64,
    pub encoder_lifecycle: EncoderLifecycle,
}

// Last successfully initialized AVC configuration, not measured throughput.
#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct EncoderLifecycleSample {
    pub applied_bps: u32,
    pub applied_fps: u32,
    pub successful_initializations: u64,
    pub rebuilds: u64,
    pub configuration_switches: u64,
    pub successful_init_us: u64,
}
#[derive(Default)]
pub struct EncoderLifecycle(std::sync::Mutex<EncoderLifecycleSample>);
impl EncoderLifecycle {
    pub fn snapshot(&self) -> EncoderLifecycleSample {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    #[cfg(any(windows,test))]
    fn initialized(&self, profile: (u32,u32), elapsed_us: u64) {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if s.successful_initializations > 0 {
            s.rebuilds += 1;
            if (s.applied_bps,s.applied_fps) != profile { s.configuration_switches += 1; }
        }
        s.applied_bps = profile.0;
        s.applied_fps = profile.1;
        s.successful_initializations += 1;
        s.successful_init_us += elapsed_us;
    }
}
#[cfg(test)]
#[test]
fn encoder_lifecycle_counts_successful_rebuilds_and_profile_switches() {
    let lifecycle = EncoderLifecycle::default();
    assert_eq!(lifecycle.snapshot().successful_initializations,0);
    lifecycle.initialized((1_000_000,24),100);
    lifecycle.initialized((1_000_000,24),200);
    lifecycle.initialized((600_000,12),300);
    let s = lifecycle.snapshot();
    assert_eq!((s.applied_bps,s.applied_fps),(600_000,12));
    assert_eq!((s.successful_initializations,s.rebuilds,s.configuration_switches,s.successful_init_us),(3,2,1,600));
}

// Actual operations, not estimates. Zero samples means unobserved.
#[derive(Default)]
pub struct EncodeStages {
    pub resize_cpu: Timing,
    pub color_i420: Timing,
    pub color_nv12: Timing,
    pub codec_software: Timing,
    pub codec_mf_cpu: Timing,
    pub codec_mf_gpu: Timing,
    pub codec_jpeg: Timing,
    pub gpu_capture_convert: Timing,
    pub encoder_init: Timing,
}
impl EncodeStages {
    pub fn snapshot(&self) -> std::collections::BTreeMap<&'static str, TimingSample> {
        [
            ("resize_cpu",self.resize_cpu.snapshot()),
            ("color_i420",self.color_i420.snapshot()),
            ("color_nv12",self.color_nv12.snapshot()),
            ("codec_software",self.codec_software.snapshot()),
            ("codec_mf_cpu",self.codec_mf_cpu.snapshot()),
            ("codec_mf_gpu",self.codec_mf_gpu.snapshot()),
            ("codec_jpeg",self.codec_jpeg.snapshot()),
            ("gpu_capture_convert",self.gpu_capture_convert.snapshot()),
            ("encoder_init",self.encoder_init.snapshot()),
        ].into_iter().collect()
    }
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct TimingSample {
    pub total_us: u64,
    pub samples: u64,
}
impl TimingSample {
    pub fn average(self) -> u64 {
        self.total_us.checked_div(self.samples).unwrap_or(0)
    }
    #[cfg(test)]
    pub fn delta(self, before: Self) -> Option<Self> {
        Some(Self { total_us: self.total_us.checked_sub(before.total_us)?,
            samples: self.samples.checked_sub(before.samples)? })
    }
}

// A total and its denominator are read together. No lock spans capture,
// encoding or a socket await. Different stages are independent observations.
#[derive(Default)]
pub struct Timing(std::sync::Mutex<TimingSample>);
impl Timing {
    pub fn snapshot(&self) -> TimingSample {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn record_us(&self, us: u64) {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        s.total_us += us;
        s.samples += 1;
    }
    pub fn record(&self, start: Instant) {
        self.record_us(start.elapsed().as_micros().min(u64::MAX as u128) as u64);
    }
}

#[cfg(test)]
#[test]
fn timing_samples_preserve_denominator_and_checked_interval() {
    let timing = Timing::default();
    timing.record_us(120);
    let before = timing.snapshot();
    timing.record_us(30);
    timing.record_us(70);
    let after = timing.snapshot();
    let interval = after.delta(before).unwrap();
    assert_eq!((interval.total_us, interval.samples, interval.average()), (100,2,50));
    assert!(before.delta(after).is_none());
    assert_eq!(TimingSample::default().average(),0);
}

// Cached scaled pixels and software color conversion are only reusable when
// the SAME DXGI duplication reports no update. All fallback/error/display
// transitions invalidate the cache.
#[cfg(windows)]
#[derive(Default)]
struct PixelCache {
    geometry: Option<(i32,i32,u32,u32)>,
    // Owns only a scaled image or compatibility screenshot. At native
    // DXGI resolution the worker borrows the readback buffer directly.
    rgba: Option<image::RgbaImage>,
    yuv: I420Cache,
}
#[cfg(windows)]
impl PixelCache {
    fn clear(&mut self) {
        self.geometry=None;
        self.rgba=None;
        self.yuv.invalidate();
    }
}

// Keep allocation identity separate from pixel provenance. Every fresh
// screenshot invalidates content, even when the allocation is reusable.
#[cfg(windows)]
#[derive(Default)]
struct I420Cache {
    buffer: Option<openh264::formats::YUVBuffer>,
    size: Option<(usize,usize)>,
    valid: bool,
}
#[cfg(windows)]
impl I420Cache {
    fn invalidate(&mut self) {self.valid=false;}
    fn refresh(&mut self, raw:&image::RgbaImage) {
        use openh264::formats::{RgbaSliceU8,YUVBuffer};
        self.valid=false;
        let size=(raw.width() as usize,raw.height() as usize);
        if self.size!=Some(size) || self.buffer.is_none() {
            self.buffer=Some(YUVBuffer::new(size.0,size.1));
            self.size=Some(size);
        }
        self.buffer.as_mut().unwrap().read_rgb(RgbaSliceU8::new(raw.as_raw(),size));
        self.valid=true;
    }
    fn current(&self)->Option<&openh264::formats::YUVBuffer> {
        if self.valid {self.buffer.as_ref()} else {None}
    }
}

pub fn dimensions(source_w: u32, source_h: u32) -> (u32, u32) {
    bounded_dimensions(source_w,source_h,false)
}

// Full HD is an explicitly negotiated GPU-only ceiling. Never upscale.
pub fn bounded_dimensions(source_w:u32,source_h:u32,full_hd:bool)->(u32,u32) {
    if source_w < 2 || source_h < 2 {return (0,0);}
    let (max_w,max_h)=if full_hd {(1920,1080)} else {(1280,720)};
    let scale=(max_w as f64/source_w as f64).min(max_h as f64/source_h as f64).min(1.0);
    let w=((source_w as f64*scale).round() as u32).max(2).min(max_w)&!1;
    let h=((source_h as f64*scale).round() as u32).max(2).min(max_h)&!1;
    (w,h)
}

/// A legacy codec request never raises the resolution ceiling.
pub fn codec_request(codec:&str)->Option<(bool,bool)> {
    match codec {
        "jpeg"=>Some((false,false)),
        "h264"=>Some((true,false)),
        "h264_1080p"=>Some((true,true)),
        _=>None
    }
}

#[cfg(windows)]
extern "C" {
    fn p2p_resize_rgba_triangle(input:*const u8,input_len:usize,sw:u32,sh:u32,
        output:*mut u8,output_len:usize,dw:u32,dh:u32)->i32;
}

#[cfg(windows)]
fn resize_avc(raw:&image::RgbaImage,w:u32,h:u32)->image::RgbaImage {
    let (sw,sh)=raw.dimensions();
    if w>=2 && h>=2 && sw>=w && sh>=h && sw<=4*w && sh<=4*h &&
        sw<=8192 && sh<=8192 && u64::from(sw)*u64::from(sh)<=34_000_000 {
        let mut out=image::RgbaImage::new(w,h);
        let result=unsafe {p2p_resize_rgba_triangle(raw.as_raw().as_ptr(),raw.as_raw().len(),sw,sh,
            out.as_mut_ptr(),out.len(),w,h)};
        if result==1 {return out;}
    }
    image::imageops::resize(raw,w,h,image::imageops::FilterType::Triangle)
}

#[cfg(windows)]
fn scale_if_needed(raw: &image::RgbaImage, h264:bool) -> anyhow::Result<Option<image::RgbaImage>> {
    let (raw_w,raw_h)=raw.dimensions();
    let (w,h)=dimensions(raw_w,raw_h);
    if w<2||h<2 {return Err(anyhow::anyhow!("display has invalid dimensions"));}
    Ok(if (raw_w,raw_h)==(w,h) {None} else {
        Some(if h264 {resize_avc(raw,w,h)} else {
            image::imageops::resize(raw,w,h,image::imageops::FilterType::Triangle)
        })
    })
}

// Round the period up to a whole nanosecond, not down to milliseconds.
// Pace from the actual iteration start: late work never creates catch-up debt.
#[cfg(any(windows, test))]
fn frame_budget(active_h264: bool, target_fps: u32) -> Duration {
    let fps = if active_h264 { target_fps.clamp(5, 30) } else { 6 } as u64;
    Duration::from_nanos((1_000_000_000 + fps - 1) / fps)
}

#[cfg(any(windows, test))]
fn frame_pacing(budget: Duration, work: Duration) -> (Duration, bool) {
    (budget.saturating_sub(work), work > budget)
}

#[cfg(test)]
#[test]
fn frame_pacing_has_precise_period_and_no_catchup_debt() {
    let budget = frame_budget(true, 30);
    assert_eq!(budget, Duration::from_nanos(33_333_334));
    assert_eq!(frame_budget(true, 60), budget);
    assert_eq!(frame_budget(true, 0), Duration::from_millis(200));
    assert_eq!(frame_budget(false, 30), Duration::from_nanos(166_666_667));
    assert_eq!(frame_pacing(budget, Duration::from_millis(10)),
        (Duration::from_nanos(23_333_334), false));
    assert_eq!(frame_pacing(budget, budget), (Duration::ZERO, false));
    assert_eq!(frame_pacing(budget, Duration::from_millis(90)), (Duration::ZERO, true));
    // A subsequent fast iteration still waits its own full remaining budget.
    assert_eq!(frame_pacing(budget, Duration::from_millis(1)),
        (Duration::from_nanos(32_333_334), false));
}

#[cfg(test)]
#[test]
fn queue_reservation_prevents_capture_without_capacity() {
    let (tx, mut rx) = mpsc::channel(2);
    let first = tx.try_reserve().unwrap();
    let second = tx.try_reserve().unwrap();
    assert!(matches!(tx.try_reserve(), Err(mpsc::error::TrySendError::Full(_))));
    first.send(1u32);
    drop(second);
    let next = tx.try_reserve().unwrap();
    next.send(2);
    assert_eq!(rx.try_recv().unwrap(),1);
    assert_eq!(rx.try_recv().unwrap(),2);
    rx.close();
    assert!(matches!(tx.try_reserve(), Err(mpsc::error::TrySendError::Closed(_))));
}

// Apply reductions immediately. Coalesce recovery increases within six seconds
// of the previous applied profile change; an existing mandatory reset can apply
// the pending profile without introducing another encoder restart.
#[cfg(any(windows,test))]
fn encoder_profile(requested: (u32,u32), applied: (u32,u32),
                   since_change: Duration, mandatory_reset: bool) -> (u32,u32) {
    if mandatory_reset || applied.0==0 || applied.1==0 ||
        requested.0<applied.0 || requested.1<applied.1 ||
        since_change>=Duration::from_secs(6) {
        requested
    } else {
        applied
    }
}

#[cfg(test)]
#[test]
fn encoder_profile_coalesces_increases_but_not_recovery_or_reductions() {
    let old=(1_350_000,24);
    let up=(1_550_000,26);
    assert_eq!(encoder_profile(up,old,Duration::from_secs(5),false),old);
    assert_eq!(encoder_profile(up,old,Duration::from_secs(6),false),up);
    assert_eq!(encoder_profile(up,old,Duration::ZERO,true),up);
    assert_eq!(encoder_profile((1_000_000,24),old,Duration::ZERO,false),(1_000_000,24));
    assert_eq!(encoder_profile((1_550_000,12),old,Duration::ZERO,false),(1_550_000,12));
    assert_eq!(encoder_profile(up,(0,0),Duration::ZERO,false),up);
    assert_eq!(encoder_profile(old,old,Duration::from_secs(60),false),old);
}

#[cfg(windows)]
pub fn spawn_frames(
    monitor: Arc<AtomicUsize>,
    h264: Arc<AtomicBool>,
    target_fps: Arc<AtomicU32>,
    bitrate: Arc<AtomicU32>,
    drops: Arc<AtomicU64>,
    udp_active: Arc<AtomicBool>,
    force_jpeg: Arc<AtomicBool>,
    full_hd_requested: Arc<AtomicBool>,
    actual_encoder: Arc<AtomicU32>,
    stats: Arc<VideoStats>,
    encoder_reset: Arc<AtomicBool>,
    video_epoch: Arc<AtomicU64>,
) -> mpsc::Receiver<(u64, Instant, Frame)> {
    let (tx, rx) = mpsc::channel(2);
    thread::spawn(move || {
        let mut encoder: Option<openh264::encoder::Encoder> = None;
        let mut hardware: Option<crate::mf_encoder::HardwareEncoder> = None;
        // No repeated expensive hardware probing on a host without a usable MFT.
        let mut hardware_failed = false;
        let mut gpu:Option<crate::mf_encoder::GpuEncoder>=None;
        let mut gpu_failed=false;
        let mut desktop_capture=crate::dxgi_capture::DesktopCapture::default();
        let mut pixels=PixelCache::default();
        let mut previous_h264 = false;
        let mut previous_full_hd=false;
        let mut previous_monitor = usize::MAX;
        let mut frames_since_reset = 0u32;
        let mut previous_profile = (0u32,0u32);
        let mut profile_changed_at = Instant::now();
        let mut previous_epoch = None;

        while !tx.is_closed() {
            if udp_active.load(Ordering::Relaxed) {
                gpu=None;
                desktop_capture.clear();
                pixels.clear();
                // The encrypted UDP preview has its own low-res capture worker.
                thread::sleep(Duration::from_millis(120));
                continue;
            }
            let started = Instant::now();
            // Tag work before capture/encoding. Never retag an in-flight frame
            // with a generation read after capture.
            let frame_epoch = video_epoch.load(Ordering::SeqCst);
            let epoch_changed = previous_epoch != Some(frame_epoch);
            // Session-local JPEG override does not modify the owner's H.264 preference.
            let active_h264 = h264.load(Ordering::Relaxed)
                && !force_jpeg.load(Ordering::Relaxed);
            let full_hd=active_h264 && full_hd_requested.load(Ordering::SeqCst);
            let selected = monitor.load(Ordering::Relaxed);
            let requested_profile = (bitrate.load(Ordering::Relaxed).clamp(400_000,4_000_000),
                           target_fps.load(Ordering::Relaxed).clamp(5,30));
            let requested_reset = encoder_reset.swap(false, Ordering::AcqRel);
            let mandatory_reset = active_h264 != previous_h264
                || full_hd!=previous_full_hd
                || epoch_changed
                || (active_h264 && requested_reset)
                || selected != previous_monitor
                || (active_h264 && gpu.is_none() && hardware.is_none() &&
                    frames_since_reset >= previous_profile.1.max(1));
            let profile = encoder_profile(requested_profile, previous_profile,
                profile_changed_at.elapsed(), mandatory_reset ||
                (encoder.is_none() && hardware.is_none() && gpu.is_none()));
            if mandatory_reset || (active_h264 && previous_profile != profile) {
                // New encoder emits fresh SPS/PPS and a decodable IDR. Repeated
                // every 30 frames so a newly attached Android viewer can recover.
                encoder = None;
                hardware = None;
                gpu=None;
                if epoch_changed || active_h264!=previous_h264 || full_hd!=previous_full_hd || selected!=previous_monitor {
                    desktop_capture.clear();
                    pixels.clear();
                }
                if active_h264!=previous_h264 || full_hd!=previous_full_hd || selected!=previous_monitor {
                    gpu_failed=false;
                }
                frames_since_reset = 0;
                previous_h264 = active_h264;
                previous_full_hd=full_hd;
                previous_monitor = selected;
                if previous_profile != profile { profile_changed_at = Instant::now(); }
                previous_profile = profile;
                previous_epoch = Some(frame_epoch);
            }

            // Reserve before capture: a full queue must not cause expensive
            // encoding of an access unit that cannot be delivered. No GOP
            // state advances on this path. Keep the reset handling above.
            let permit = match tx.try_reserve() {
                Ok(permit) => permit,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    stats.capture_backpressure_skips.fetch_add(1, Ordering::Relaxed);
                    // Preserve the existing congestion signal, but distinguish
                    // a skipped capture from a dropped encoded access unit.
                    stats.queue_drops.fetch_add(1, Ordering::Relaxed);
                    drops.fetch_add(1, Ordering::Relaxed);
                    let work = started.elapsed();
                    let (delay, missed) = frame_pacing(frame_budget(active_h264, profile.1), work);
                    stats.frame_work.record_us(work.as_micros().min(u64::MAX as u128) as u64);
                    if missed { stats.frame_budget_misses.fetch_add(1, Ordering::Relaxed); }
                    if !delay.is_zero() { thread::sleep(delay); }
                    continue;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => break,
            };
            match capture(selected, active_h264, full_hd, profile, &mut encoder, &mut hardware,
                          &mut hardware_failed, &actual_encoder, &mut desktop_capture, &mut pixels, &mut gpu, &mut gpu_failed, &stats) {
                Ok(Some(frame)) => {
                    frames_since_reset += 1;
                    permit.send((frame_epoch, Instant::now(), frame));
                }
                Ok(None) => (),
                Err(_) => {
                    encoder = None;
                    hardware = None;
                    gpu=None;
                    desktop_capture.clear();
                    pixels.clear();
                    frames_since_reset = 0;
                    thread::sleep(Duration::from_millis(200));
                }
            }

            // Pace at the applied encoder profile, not a pending increase.
            // Reductions and mandatory resets are handled at the iteration boundary.
            let work = started.elapsed();
            let (delay, missed) = frame_pacing(frame_budget(active_h264, profile.1), work);
            stats.frame_work.record_us(work.as_micros().min(u64::MAX as u128) as u64);
            if missed { stats.frame_budget_misses.fetch_add(1, Ordering::Relaxed); }
            if !delay.is_zero() { thread::sleep(delay); }
        }
    });
    rx
}

#[cfg(not(windows))]
pub fn spawn_frames(
    _monitor: Arc<AtomicUsize>,
    _h264: Arc<AtomicBool>,
    _target_fps: Arc<AtomicU32>,
    _bitrate: Arc<AtomicU32>,
    _drops: Arc<AtomicU64>,
    _udp_active: Arc<AtomicBool>,
    _force_jpeg: Arc<AtomicBool>,
    _full_hd_requested: Arc<AtomicBool>,
    _actual_encoder: Arc<AtomicU32>,
    _stats: Arc<VideoStats>,
    _encoder_reset: Arc<AtomicBool>,
    _video_epoch: Arc<AtomicU64>,
) -> mpsc::Receiver<(u64, Instant, Frame)> {
    let (_tx, rx) = mpsc::channel(1);
    rx
}

#[cfg(windows)]
fn capture(
    screen_index: usize,
    h264: bool,
    full_hd: bool,
    profile: (u32,u32),
    encoder: &mut Option<openh264::encoder::Encoder>,
    hardware: &mut Option<crate::mf_encoder::HardwareEncoder>,
    hardware_failed: &mut bool,
    actual_encoder: &AtomicU32,
    desktop_capture: &mut crate::dxgi_capture::DesktopCapture,
    cache: &mut PixelCache,
    gpu: &mut Option<crate::mf_encoder::GpuEncoder>,
    gpu_failed: &mut bool,
    stats: &VideoStats,
) -> anyhow::Result<Option<Frame>> {
    use anyhow::{anyhow, Context};
    use image::{codecs::jpeg::JpegEncoder, RgbaImage};
    use openh264::{
        encoder::{BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, RateControlMode},
        OpenH264API,
    };
    use crate::dxgi_capture::{desktop_allowed,Read};
    let capture_start=Instant::now();
    if !desktop_allowed() {
        desktop_capture.clear();
        cache.clear();
        return Err(anyhow!("interactive desktop unavailable"));
    }
    let screen = screenshots::Screen::all()?.into_iter().nth(screen_index)
        .context("selected display not available")?;
    let info=&screen.display_info;
    let geometry=(info.x,info.y,info.width,info.height);
    if cache.geometry!=Some(geometry) {cache.clear();}
    use crate::mf_encoder::{GpuEncoder,GpuRead};
    // Never hold two desktop duplications for the same output.
    if h264 && !*gpu_failed {
        if gpu.as_ref().is_some_and(|g|!g.matches(geometry,profile)){*gpu=None;}
        if gpu.is_none() {
            desktop_capture.clear();cache.clear();*hardware=None;*encoder=None;
            let init=Instant::now();
            *gpu=GpuEncoder::new(geometry,profile,bounded_dimensions(info.width,info.height,full_hd));
            stats.stages.encoder_init.record(init);
            if gpu.is_none(){*gpu_failed=true;} else {
                stats.encoder_lifecycle.initialized(profile,init.elapsed().as_micros().min(u64::MAX as u128) as u64);
            }
        }
        if let Some(g)=gpu.as_mut() {
            let (w,h)=g.size;
            match g.read() {
                GpuRead::Frame{bytes,fresh,capture_us,encode_us}=>{
                    let mut packet=Vec::with_capacity(bytes.len()+4);
                    packet.extend_from_slice(&(w as u16).to_be_bytes());
                    packet.extend_from_slice(&(h as u16).to_be_bytes());packet.extend_from_slice(&bytes);
                    stats.capture_backend.store(2,Ordering::Relaxed);
                    if fresh{stats.fresh_frames.fetch_add(1,Ordering::Relaxed);}
                    else{stats.reused_frames.fetch_add(1,Ordering::Relaxed);}
                    stats.capture.record_us(capture_us);
                    stats.encode.record_us(encode_us);
                    // GPU read includes capture, video processor resize and
                    // conversion. Do not invent separate GPU stage durations.
                    stats.stages.gpu_capture_convert.record_us(capture_us);
                    stats.stages.codec_mf_gpu.record_us(encode_us);
                    actual_encoder.store(3,Ordering::Relaxed);
                    return Ok(Some((protocol::AVC,packet)));
                }
                GpuRead::Idle=>return Ok(None),
                GpuRead::Blocked=>{*gpu=None;return Err(anyhow!("GPU desktop capture blocked"));}
                GpuRead::Failed=>{*gpu=None;*gpu_failed=true;}
            }
        }
    } else {*gpu=None;}

    // Legacy JPEG behavior is retained for protocol compatibility.
    let result=if h264 {desktop_capture.read(geometry)}
        else {desktop_capture.clear();Read::Fallback};
    let (fallback,backend,reused)=match result {
        Read::Fresh=>(None,2,false),
        Read::Reused if cache.geometry==Some(geometry) && desktop_capture.image().is_some()=>(None,2,true),
        // Never reuse a stale cached image after losing its provenance.
        Read::Reused=>{desktop_capture.clear();cache.clear();return Ok(None);}
        Read::Blocked=>{cache.clear();return Err(anyhow!("desktop capture blocked"));}
        Read::Fallback=>{
            cache.clear();
            if !desktop_allowed(){return Err(anyhow!("interactive desktop unavailable"));}
            let pixels=screen.capture()?;
            let (rw,rh)=(pixels.width(),pixels.height());
            (Some(RgbaImage::from_raw(rw,rh,pixels.into_raw()).context("invalid capture buffer")?),1,false)
        }
    };
    if !desktop_allowed(){
        desktop_capture.clear();
        cache.clear();
        return Err(anyhow!("desktop changed during capture"));
    }
    stats.capture_backend.store(backend,Ordering::Relaxed);
    if reused {stats.reused_frames.fetch_add(1,Ordering::Relaxed);}
    else {stats.fresh_frames.fetch_add(1,Ordering::Relaxed);}
    stats.capture.record(capture_start);
    let encode_start=Instant::now();
    if !reused {
        let resize_start=Instant::now();
        cache.rgba=if let Some(rgba)=fallback {
            // Compatibility capture already owns its source buffer.
            let scaled=scale_if_needed(&rgba,h264)?;
            if scaled.is_some() {stats.stages.resize_cpu.record(resize_start);}
            Some(scaled.unwrap_or(rgba))
        } else {
            // DXGI owns the raw image throughout this synchronous encode.
            // Resize directly from it, or borrow it at matching dimensions.
            let scaled=scale_if_needed(desktop_capture.image().context("DXGI frame missing")?,h264)?;
            if scaled.is_some() {stats.stages.resize_cpu.record(resize_start);}
            scaled
        };
        cache.yuv.invalidate();
        cache.geometry=Some(geometry);
    } else if cache.rgba.is_some() {
        // Count only actual cached resized images; native-size reuse needs
        // neither a resize nor an allocation.
        stats.resize_cache_hits.fetch_add(1,Ordering::Relaxed);
    }
    let image=cache.rgba.as_ref().or_else(|| {
        if backend==2 {desktop_capture.image()} else {None}
    }).context("capture frame missing")?;
    let (w,h)=image.dimensions();
    if h264 {
        // Hardware is classified only after a successfully emitted, validated AVC unit.
        if hardware.as_ref().is_some_and(|e|e.dimensions()!=(w,h)) { *hardware=None; }
        if hardware.is_none() && !*hardware_failed {
            let init=Instant::now();
            *hardware=crate::mf_encoder::HardwareEncoder::new(w,h,profile.1,profile.0);
            stats.stages.encoder_init.record(init);
            if hardware.is_none() { *hardware_failed=true; } else {
                stats.encoder_lifecycle.initialized(profile,init.elapsed().as_micros().min(u64::MAX as u128) as u64);
            }
        }
        if let Some(hw)=hardware.as_mut() {
            if let Some(bytes)=hw.encode(image.as_raw(),reused,&stats.stages) {
                let mut packet=Vec::with_capacity(bytes.len()+4);
                packet.extend_from_slice(&(w as u16).to_be_bytes());
                packet.extend_from_slice(&(h as u16).to_be_bytes());
                packet.extend_from_slice(&bytes);
                actual_encoder.store(2,Ordering::Relaxed);
                stats.encode.record(encode_start);
                return Ok(Some((protocol::AVC,packet)));
            }
            // Fail closed to the validated software encoder with a fresh IDR.
            *hardware=None;
            *hardware_failed=true;
            *encoder=None;
        }
        if encoder.is_none() {
            let options = EncoderConfig::new()
                .bitrate(BitRate::from_bps(profile.0))
                .max_frame_rate(FrameRate::from_hz(profile.1 as f32))
                .intra_frame_period(IntraFramePeriod::from_num_frames(profile.1))
                .rate_control_mode(RateControlMode::Bitrate)
                .skip_frames(false);
            let init=Instant::now();
            let created=Encoder::with_api_config(OpenH264API::from_source(), options);
            stats.stages.encoder_init.record(init);
            *encoder = Some(created?);
            stats.encoder_lifecycle.initialized(profile,init.elapsed().as_micros().min(u64::MAX as u128) as u64);
        }
        if reused && cache.yuv.current().is_some() {
            stats.yuv_cache_hits.fetch_add(1,Ordering::Relaxed);
        } else {
            let convert=Instant::now();
            cache.yuv.refresh(image);
            stats.stages.color_i420.record(convert);
        }
        let yuv=cache.yuv.current().context("YUV frame missing")?;
        let codec=Instant::now();
        let encoded = encoder.as_mut().context("encoder unavailable")?.encode(yuv);
        let bytes = encoded.map(|stream|stream.to_vec());
        stats.stages.codec_software.record(codec);
        let bytes=bytes?;
        if bytes.is_empty() { return Ok(None); }
        let mut output = Vec::with_capacity(bytes.len() + 4);
        output.extend_from_slice(&(w as u16).to_be_bytes());
        output.extend_from_slice(&(h as u16).to_be_bytes());
        output.extend_from_slice(&bytes); // one Annex-B H264 access unit
        if output.len() > 2 * 1024 * 1024 { return Err(anyhow!("encoded AVC frame too large")); }
        actual_encoder.store(1,Ordering::Relaxed);
        stats.encode.record(encode_start);
        Ok(Some((protocol::AVC, output)))
    } else {
        let mut bytes = Vec::new();
        let codec=Instant::now();
        let encoded=JpegEncoder::new_with_quality(&mut bytes, 58).encode_image(image);
        stats.stages.codec_jpeg.record(codec);
        encoded?;
        actual_encoder.store(0,Ordering::Relaxed);
        stats.encode.record(encode_start);
        Ok(Some((protocol::FRAME, bytes)))
    }
}

/// Separate low-bandwidth preview used ONLY after an authenticated V0.10
/// UDP handshake. Never captures lock/UAC secure desktops.
#[cfg(windows)]
pub fn capture_udp_jpeg(index: usize) -> anyhow::Result<Vec<u8>> {
    use anyhow::Context;
    use image::{codecs::jpeg::JpegEncoder, imageops::FilterType, DynamicImage, RgbaImage};
    let display = screenshots::Screen::all()?.into_iter().nth(index)
        .context("selected display missing for UDP preview")?;
    let captured = display.capture()?;
    let image = RgbaImage::from_raw(
        captured.width(), captured.height(), captured.into_raw()
    ).context("invalid screen capture bytes")?;
    let resized = DynamicImage::ImageRgba8(image)
        .resize(640, 360, FilterType::Triangle);
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 40).encode_image(&resized)?;
    Ok(jpeg)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resolution_is_bounded_even_and_aspect_preserved_approximately() {
        for (w, h) in [(1920,1080), (3440,1440), (1080,1920), (640,480), (1,1)] {
            let (out_w, out_h) = dimensions(w,h);
            if w < 2 || h < 2 { assert_eq!((out_w,out_h),(0,0));continue; }
            assert!(out_w <= 1280 && out_h <= 720);
            assert_eq!(out_w % 2,0);
            assert_eq!(out_h % 2,0);
        }
        assert_eq!(dimensions(1920,1080), (1280,720));
    }

    #[test]
    fn full_hd_ceiling_is_explicit_and_never_upscales() {
        assert_eq!(codec_request("h264"),Some((true,false)));
        assert_eq!(codec_request("h264_1080p"),Some((true,true)));
        assert_eq!(codec_request("jpeg"),Some((false,false)));
        assert_eq!(codec_request("h264_4k"),None);
        assert_eq!(bounded_dimensions(1920,1080,true),(1920,1080));
        assert_eq!(bounded_dimensions(3840,2160,true),(1920,1080));
        assert_eq!(bounded_dimensions(1280,720,true),(1280,720));
        assert_eq!(bounded_dimensions(1920,1080,false),(1280,720));
        assert_eq!(bounded_dimensions(1,1080,true),(0,0));
        for (w,h) in [(3440,1440),(1080,1920),(1921,1081),(640,481),(u32::MAX,u32::MAX)] {
            let (x,y)=bounded_dimensions(w,h,true);
            assert!(x<=1920 && y<=1080 && x<=w && y<=h && x%2==0 && y%2==0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn full_hd_real_avc_roundtrip_with_encrypted_packet() {
        use openh264::{encoder::{Encoder,EncoderConfig,BitRate,FrameRate,IntraFramePeriod,RateControlMode},
            formats::{YUVBuffer,RgbaSliceU8,YUVSource},OpenH264API,decoder::Decoder};
        // Generated pixels, actual codec operations; not desktop or FPS evidence.
        let (w,h)=(1920usize,1080usize);
        let mut rgba=vec![0u8;w*h*4];
        for (i,p) in rgba.chunks_exact_mut(4).enumerate() {
            p.copy_from_slice(&[((i%w)/16) as u8,((i/w)/8) as u8,90,255]);
        }
        let mut yuv=YUVBuffer::from_rgb_source(RgbaSliceU8::new(&rgba,(w,h)));
        let cfg=EncoderConfig::new().bitrate(BitRate::from_bps(4_000_000))
            .max_frame_rate(FrameRate::from_hz(30.0))
            .intra_frame_period(IntraFramePeriod::from_num_frames(30))
            .rate_control_mode(RateControlMode::Bitrate).skip_frames(false);
        let mut enc=Encoder::with_api_config(OpenH264API::from_source(),cfg).unwrap();
        let mut dec=Decoder::new().unwrap();
        let key=protocol::new_secret();
        for frame in 0..3 {
            if frame>0 {
                for p in rgba.chunks_exact_mut(4).take(w*64) {p[2]=90+frame*20;}
                yuv.read_rgb(RgbaSliceU8::new(&rgba,(w,h)));
            }
            let bytes=enc.encode(&yuv).unwrap().to_vec();
            assert!(!bytes.is_empty());
            let types:Vec<u8>=openh264::nal_units(&bytes).map(|nal| {
                let body=nal.strip_prefix(&[0,0,0,1]).or_else(||nal.strip_prefix(&[0,0,1])).unwrap();
                body[0]&31
            }).collect();
            if frame==0 {assert!(types.contains(&7)&&types.contains(&8)&&types.contains(&5));}
            let mut payload=vec![0x07,0x80,0x04,0x38];
            payload.extend_from_slice(&bytes);
            assert!(payload.len()<=2*1024*1024);
            let encrypted=protocol::encrypt(&key,protocol::AVC,&payload).unwrap();
            let (kind,decoded)=protocol::decrypt(&key,&encrypted).unwrap();
            assert_eq!(kind,protocol::AVC);
            assert_eq!(&decoded[..4],&[0x07,0x80,0x04,0x38]);
            assert_eq!(dec.decode(&decoded[4..]).unwrap().unwrap().dimensions(),(w,h));
        }
    }

    #[cfg(windows)]
    #[test]
    fn scale_only_allocates_when_dimensions_require_it() {
        let native=image::RgbaImage::from_pixel(640,480,image::Rgba([12,34,56,255]));
        assert!(scale_if_needed(&native,true).unwrap().is_none());
        let large=image::RgbaImage::from_pixel(1920,1080,image::Rgba([12,34,56,255]));
        let resized=scale_if_needed(&large,true).unwrap().unwrap();
        assert_eq!(resized.dimensions(),(1280,720));
        assert_eq!(*resized.get_pixel(640,360),image::Rgba([12,34,56,255]));
        let odd=image::RgbaImage::from_pixel(641,481,image::Rgba([1,2,3,255]));
        assert_eq!(scale_if_needed(&odd,true).unwrap().unwrap().dimensions(),(640,480));
        assert!(scale_if_needed(&image::RgbaImage::new(1,1),true).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn avc_triangle_kernel_matches_reference_and_rejects_invalid_buffers() {
        for (sw,sh,w,h) in [(192,108,128,72),(160,120,80,60),(161,121,160,120),
                           (128,96,32,24),(64,64,16,16),(32,24,8,6)] {
            let src=image::RgbaImage::from_fn(sw,sh,|x,y|image::Rgba([
                ((x*37+y*17)%256) as u8,
                if (x+y)%2==0 {255} else {0},
                ((x*3+y*11)%256) as u8,255]));
            let mut actual=image::RgbaImage::new(w,h);
            assert_eq!(unsafe{p2p_resize_rgba_triangle(src.as_raw().as_ptr(),src.len(),sw,sh,
                actual.as_mut_ptr(),actual.len(),w,h)},1);
            let expected=image::imageops::resize(&src,w,h,image::imageops::FilterType::Triangle);
            let max_error=actual.as_raw().iter().zip(expected.as_raw())
                .map(|(&a,&b)|a.abs_diff(b)).max().unwrap();
            assert!(max_error<=2,"triangle mismatch {}x{} to {}x{}: {}",sw,sh,w,h,max_error);
            assert_eq!(resize_avc(&src,w,h),actual);
        }
        let input=[0u8;64];
        let mut output=[77u8;16];
        assert_eq!(unsafe{p2p_resize_rgba_triangle(input.as_ptr(),63,4,4,
            output.as_mut_ptr(),16,2,2)},0);
        assert_eq!(output,[77;16]);
        let src=image::RgbaImage::from_pixel(64,64,image::Rgba([14,25,36,255]));
        assert_eq!(resize_avc(&src,8,8),
            image::imageops::resize(&src,8,8,image::imageops::FilterType::Triangle));
    }

    #[cfg(windows)]
    #[test]
    fn i420_allocation_reused_but_content_invalidated_and_reconverted() {
        use openh264::formats::{RgbaSliceU8,YUVBuffer,YUVSource};
        let mut cache=I420Cache::default();
        assert!(cache.current().is_none());
        let first=image::RgbaImage::from_pixel(64,48,image::Rgba([200,20,10,255]));
        cache.refresh(&first);
        let initial=cache.current().unwrap().y().as_ptr();
        let old=cache.current().unwrap().y().to_vec();
        cache.invalidate();
        assert!(cache.current().is_none());
        let second=image::RgbaImage::from_fn(64,48,|x,y|image::Rgba([
            (x*3) as u8,(y*5) as u8,((x+y)*2) as u8,255]));
        cache.refresh(&second);
        let actual=cache.current().unwrap();
        let expected=YUVBuffer::from_rgb_source(RgbaSliceU8::new(second.as_raw(),(64,48)));
        assert_eq!(actual.y().as_ptr(),initial);
        assert_ne!(actual.y(),old.as_slice());
        assert_eq!(actual.y(),expected.y());
        assert_eq!(actual.u(),expected.u());
        assert_eq!(actual.v(),expected.v());
        cache.invalidate();
        let resized=image::RgbaImage::from_pixel(32,24,image::Rgba([9,17,250,255]));
        cache.refresh(&resized);
        let actual=cache.current().unwrap();
        assert_eq!(actual.y().len(),32*24);
        assert_eq!(actual.u().len(),32*24/4);
        let expected=YUVBuffer::from_rgb_source(RgbaSliceU8::new(resized.as_raw(),(32,24)));
        assert_eq!(actual.y(),expected.y());
        assert_eq!(actual.u(),expected.u());
        assert_eq!(actual.v(),expected.v());
        cache.invalidate();
        assert!(cache.current().is_none());
    }

    #[cfg(windows)]
    #[test]
    fn software_h264_encoder_emits_annex_b_start_codes() {
        use openh264::{encoder::Encoder, formats::{RgbaSliceU8, YUVBuffer}};
        let rgb = vec![100u8; 64 * 64 * 4];
        let source = RgbaSliceU8::new(&rgb, (64, 64));
        let yuv = YUVBuffer::from_rgb_source(source);
        let mut encoder = Encoder::new().expect("openh264 encoder initialized");
        let first = encoder.encode(&yuv).expect("test frame encoded").to_vec();
        assert!(!first.is_empty());
        assert!(first.windows(3).any(|chunk| chunk == [0u8,0,1]));
    }
}
