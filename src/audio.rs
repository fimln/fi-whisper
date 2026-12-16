use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use rubato::audioadapter_buffers::owned::InterleavedOwned;
use rubato::{Fft, FixedSync, Resampler};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

pub const RATE: u32 = 16_000;
pub const LIMIT: Duration = Duration::from_secs(120);
const DRAIN_EVERY: Duration = Duration::from_millis(20);
const MAX_TAIL_NS: u64 = 240_000_000;
const QUIET_NS: u64 = 60_000_000;
const STOP_GRACE: Duration = Duration::from_nanos(MAX_TAIL_NS + 500_000_000);

#[derive(Default)]
pub struct Meter {
    peak: AtomicU32,
    pub ready: AtomicBool,
}

fn mic_ready(bluetooth: bool, power: f32, elapsed: u64) -> bool {
    !bluetooth || power >= 1e-7 || elapsed >= 2_500_000_000
}

fn tail_end(stop: u64, active_until: u64) -> u64 {
    stop.max(active_until).min(stop.saturating_add(MAX_TAIL_NS))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Mic {
    pub id: String,
    pub name: String,
}

pub fn list_inputs() -> Result<(Vec<Mic>, Option<String>), String> {
    let host = cpal::default_host();
    let default = host
        .default_input_device()
        .and_then(|d| d.id().ok())
        .map(|id| id.to_string());
    let devices = host
        .input_devices()
        .map_err(|e| format!("Perangkat input tidak dapat dibaca: {e}"))?;
    let mics = devices
        .filter_map(|d| {
            let id = d.id().ok()?.to_string();
            let name = d
                .description()
                .map(|desc| desc.name().to_owned())
                .unwrap_or_else(|_| id.clone());
            Some(Mic { id, name })
        })
        .collect();
    Ok((mics, default))
}

pub struct Recording {
    pub samples: Vec<f32>,
    pub captured: Duration,
    pub hit_limit: bool,
}

pub enum CaptureEnd {
    Done(Recording),
    Cancelled,
    Failed(String),
}

enum Signal {
    Stop,
    Cancel,
}

pub struct Capture {
    signal: mpsc::Sender<Signal>,
    pub level: Arc<Meter>,
    timeline: Arc<CaptureTimeline>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.cancel();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Capture {
    pub fn stop(&self) {
        self.timeline.stop();
        let _ = self.signal.send(Signal::Stop);
    }

    pub fn cancel(&self) {
        let _ = self.signal.send(Signal::Cancel);
    }
}

pub fn start(mic: Option<String>, on_end: impl FnOnce(CaptureEnd) + Send + 'static) -> Result<Capture, String> {
    start_inner(mic, None, on_end)
}

pub fn start_stream(
    mic: Option<String>,
    sink: tokio::sync::mpsc::Sender<Vec<u8>>,
    on_end: impl FnOnce(CaptureEnd) + Send + 'static,
) -> Result<Capture, String> {
    start_inner(mic, Some(sink), on_end)
}

fn start_inner(
    mic: Option<String>,
    sink: Option<tokio::sync::mpsc::Sender<Vec<u8>>>,
    on_end: impl FnOnce(CaptureEnd) + Send + 'static,
) -> Result<Capture, String> {
    let (signal, signal_rx) = mpsc::channel();
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let level = Arc::new(Meter::default());
    let thread_level = Arc::clone(&level);
    let timeline = Arc::new(CaptureTimeline::new());
    let thread_timeline = Arc::clone(&timeline);
    let thread = thread::Builder::new()
        .name("fi-whisper-capture".into())
        .spawn(move || capture_thread(mic, signal_rx, ready_tx, thread_level, thread_timeline, sink, on_end))
        .map_err(|e| format!("Thread audio gagal dibuat: {e}"))?;
    match ready_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(())) => Ok(Capture {
            signal,
            level,
            timeline,
            thread: Some(thread),
        }),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("Mikrofon tidak merespons saat dibuka.".into()),
    }
}

struct CaptureTimeline {
    epoch: Instant,
    qpc_frequency: u64,
    stop_ns: AtomicU64,
    reached: AtomicBool,
    last_callback_ns: AtomicU64,
}

impl CaptureTimeline {
    fn new() -> Self {
        let mut frequency = 0;
        unsafe {
            QueryPerformanceFrequency(&mut frequency);
        }
        Self {
            qpc_frequency: frequency.max(0) as u64,
            epoch: Instant::now(),
            stop_ns: AtomicU64::new(u64::MAX),
            reached: AtomicBool::new(false),
            last_callback_ns: AtomicU64::new(0),
        }
    }

    fn now_ns(&self) -> u64 {
        self.epoch.elapsed().as_nanos() as u64
    }

    fn capture_start_ns(&self, capture: cpal::StreamInstant) -> Option<u64> {
        let mut counter = 0;
        if unsafe { QueryPerformanceCounter(&mut counter) } == 0 || self.qpc_frequency == 0 {
            return None;
        }
        let now = self.now_ns();
        let qpc_ns = counter as i128 * 1_000_000_000 / i128::from(self.qpc_frequency);
        let age = qpc_ns - capture.as_nanos() as i128;
        if !(0..=2_000_000_000).contains(&age) {
            return None;
        }
        Some(now.saturating_sub(age as u64))
    }

    fn stop(&self) {
        self.stop_ns.fetch_min(self.now_ns(), Ordering::SeqCst);
    }

    fn frames_before_stop(&self, start_ns: u64, frames: usize, rate: u32, stop: u64) -> usize {
        let duration = frames as u64 * 1_000_000_000 / u64::from(rate);
        if start_ns.saturating_add(duration) < stop {
            return frames;
        }
        ((u128::from(stop.saturating_sub(start_ns)) * u128::from(rate)).div_ceil(1_000_000_000) as usize).min(frames)
    }
}

struct Shared {
    overflow: AtomicBool,
    invalid_timestamp: AtomicBool,
    level: Arc<Meter>,
    error: Mutex<Option<String>>,
    timeline: Arc<CaptureTimeline>,
}

fn capture_thread(
    mic: Option<String>,
    signal: mpsc::Receiver<Signal>,
    ready: mpsc::SyncSender<Result<(), String>>,
    level: Arc<Meter>,
    timeline: Arc<CaptureTimeline>,
    sink: Option<tokio::sync::mpsc::Sender<Vec<u8>>>,
    on_end: impl FnOnce(CaptureEnd),
) {
    let shared = Arc::new(Shared {
        overflow: AtomicBool::new(false),
        invalid_timestamp: AtomicBool::new(false),
        level,
        error: Mutex::new(None),
        timeline: Arc::clone(&timeline),
    });
    let (stream, mut consumer, rate) = match open(mic, Arc::clone(&shared)) {
        Ok(v) => {
            if ready.send(Ok(())).is_err() {
                return;
            }
            v
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let mut streaming = match sink.map(|sink| StreamingPcm::new(rate, sink)).transpose() {
        Ok(s) => s,
        Err(e) => {
            on_end(CaptureEnd::Failed(e));
            return;
        }
    };
    let limit = rate as usize * LIMIT.as_secs() as usize;
    let mut buffer = CaptureBuffer::new(rate, streaming.is_some());
    let started = Instant::now();
    let end = loop {
        let signal = signal.recv_timeout(DRAIN_EVERY);
        if matches!(signal, Ok(Signal::Cancel) | Err(RecvTimeoutError::Disconnected)) {
            drop(stream);
            shared.level.peak.store(0, Ordering::Relaxed);
            on_end(CaptureEnd::Cancelled);
            return;
        }
        buffer.drain(&mut consumer, limit);
        if let Some(e) = capture_error(&shared) {
            break Err(e);
        }
        if let Some(s) = &mut streaming {
            if let Err(e) = s.push(&buffer.samples, false) {
                break Err(e);
            }
            buffer.samples.clear();
        }
        if buffer.total >= limit {
            break Ok(true);
        }
        if timeline.reached.load(Ordering::Acquire) {
            break Ok(false);
        }
        let stop = timeline.stop_ns.load(Ordering::SeqCst);
        if stop != u64::MAX && timeline.now_ns().saturating_sub(stop) >= STOP_GRACE.as_nanos() as u64 {
            break Err("Mikrofon tidak mengirim ekor rekaman tepat waktu; audio dibuang.".into());
        }
        let last = timeline.last_callback_ns.load(Ordering::Relaxed);
        if started.elapsed() >= Duration::from_secs(5) && timeline.now_ns().saturating_sub(last) >= 2_000_000_000 {
            break Err("Mikrofon berhenti mengirim audio; rekaman dibatalkan.".into());
        }
    };
    let _ = stream.pause();
    drop(stream);
    shared.level.peak.store(0, Ordering::Relaxed);
    let end = capture_error(&shared).map_or(end, Err);
    let hit_limit = match end {
        Ok(hit) => hit,
        Err(e) => return on_end(CaptureEnd::Failed(e)),
    };
    buffer.drain(&mut consumer, limit);
    let hit_limit = hit_limit || buffer.total >= limit;
    let captured = Duration::from_secs_f64(buffer.total as f64 / rate as f64);
    if let Some(mut s) = streaming {
        match s.push(&buffer.samples, true) {
            Ok(()) => on_end(CaptureEnd::Done(Recording {
                samples: Vec::new(),
                captured,
                hit_limit,
            })),
            Err(e) => on_end(CaptureEnd::Failed(e)),
        }
        return;
    }
    match resample(buffer.samples, rate) {
        Ok(samples) => on_end(CaptureEnd::Done(Recording {
            samples,
            captured,
            hit_limit,
        })),
        Err(e) => on_end(CaptureEnd::Failed(e)),
    }
}

fn capture_error(shared: &Shared) -> Option<String> {
    if shared.invalid_timestamp.load(Ordering::Relaxed) {
        return Some("Timestamp mikrofon tidak valid; rekaman dibatalkan.".into());
    }
    if shared.overflow.load(Ordering::Relaxed) {
        return Some("Buffer audio penuh; rekaman dihentikan agar tidak ada audio yang hilang diam-diam.".into());
    }
    shared.error.lock().ok().and_then(|mut e| e.take())
}

struct CaptureBuffer {
    samples: Vec<f32>,
    total: usize,
}

impl CaptureBuffer {
    fn new(rate: u32, streaming: bool) -> Self {
        Self {
            samples: Vec::with_capacity(rate as usize * if streaming { 2 } else { 15 }),
            total: 0,
        }
    }

    fn drain(&mut self, consumer: &mut rtrb::Consumer<f32>, limit: usize) {
        let n = consumer.slots().min(limit.saturating_sub(self.total));
        if let Ok(chunk) = consumer.read_chunk(n) {
            let (a, b) = chunk.as_slices();
            self.samples.extend_from_slice(a);
            self.samples.extend_from_slice(b);
            self.total += n;
            chunk.commit_all();
        }
    }
}

fn open(mic: Option<String>, shared: Arc<Shared>) -> Result<(cpal::Stream, rtrb::Consumer<f32>, u32), String> {
    let host = cpal::default_host();
    let device = match &mic {
        Some(id) => id
            .parse()
            .ok()
            .and_then(|id| host.device_by_id(&id))
            .ok_or("Mikrofon pilihan tidak ditemukan. Pilih ulang di Pengaturan.")?,
        None => host
            .default_input_device()
            .ok_or("Tidak ada mikrofon default di sistem.")?,
    };
    let supported = device
        .default_input_config()
        .map_err(|e| describe(&e, "Konfigurasi mikrofon tidak dapat dibaca"))?;
    let format = supported.sample_format();
    let mut config: cpal::StreamConfig = supported.into();
    config.buffer_size = cpal::BufferSize::Fixed(config.sample_rate / 10);
    let channels = config.channels as usize;
    if channels == 0 {
        return Err("Mikrofon melaporkan 0 channel.".into());
    }
    let (producer, consumer) = rtrb::RingBuffer::new(config.sample_rate as usize * 2);
    let stream = match format {
        SampleFormat::I8 => build::<i8>(&device, &config, producer, shared),
        SampleFormat::I16 => build::<i16>(&device, &config, producer, shared),
        SampleFormat::I24 => build::<cpal::I24>(&device, &config, producer, shared),
        SampleFormat::I32 => build::<i32>(&device, &config, producer, shared),
        SampleFormat::U8 => build::<u8>(&device, &config, producer, shared),
        SampleFormat::U16 => build::<u16>(&device, &config, producer, shared),
        SampleFormat::U32 => build::<u32>(&device, &config, producer, shared),
        SampleFormat::F32 => build::<f32>(&device, &config, producer, shared),
        SampleFormat::F64 => build::<f64>(&device, &config, producer, shared),
        other => return Err(format!("Format sampel mikrofon tidak didukung: {other}")),
    }?;
    stream
        .play()
        .map_err(|e| describe(&e, "Mikrofon tidak dapat dimulai"))?;
    Ok((stream, consumer, config.sample_rate))
}

struct MicInput {
    rate: u32,
    channels: usize,
    bluetooth: bool,
    first_audio: Option<u64>,
    active_until: u64,
}

impl MicInput {
    fn push<T: Sample>(&mut self, data: &[T], start: u64, producer: &mut rtrb::Producer<f32>, shared: &Shared)
    where
        f32: FromSample<T>,
    {
        if shared.timeline.reached.load(Ordering::Relaxed) {
            return;
        }
        let rate = self.rate;
        let channels = self.channels;
        let mut offset = 0usize;
        while offset < data.len() / channels {
            let at = start + offset as u64 * 1_000_000_000 / u64::from(rate);
            let frames = (data.len() / channels - offset).min((rate / 100).max(1) as usize);
            let stop = shared.timeline.stop_ns.load(Ordering::SeqCst);
            let deadline = tail_end(stop, self.active_until);
            let keep = shared.timeline.frames_before_stop(at, frames, rate, deadline);
            if keep == 0 {
                shared.timeline.reached.store(true, Ordering::Release);
                break;
            }
            let power = push_frames(
                &data[offset * channels..(offset + keep) * channels],
                channels,
                producer,
                &shared.overflow,
                &shared.level.peak,
            );
            let elapsed = at.saturating_sub(*self.first_audio.get_or_insert(at));
            if mic_ready(self.bluetooth, power, elapsed) {
                shared.level.ready.store(true, Ordering::Relaxed);
            }
            offset += keep;
            let end = start + offset as u64 * 1_000_000_000 / u64::from(rate);
            if power >= 1e-4 {
                self.active_until = end + QUIET_NS;
            }
            if end >= tail_end(stop, self.active_until) {
                shared.timeline.reached.store(true, Ordering::Release);
                break;
            }
        }
    }
}

fn build<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mut producer: rtrb::Producer<f32>,
    shared: Arc<Shared>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = config.channels as usize;
    let errors = Arc::clone(&shared);
    let rate = config.sample_rate;
    let bluetooth = device
        .description()
        .is_ok_and(|d| d.interface_type() == cpal::InterfaceType::Bluetooth);
    let mut input = MicInput {
        rate,
        channels,
        bluetooth,
        first_audio: None,
        active_until: 0,
    };
    device
        .build_input_stream(
            *config,
            move |data: &[T], info: &cpal::InputCallbackInfo| {
                let now = shared.timeline.now_ns();
                shared.timeline.last_callback_ns.store(now, Ordering::Relaxed);
                let Some(start) = shared.timeline.capture_start_ns(info.timestamp().capture) else {
                    shared.invalid_timestamp.store(true, Ordering::Relaxed);
                    return;
                };
                input.push(data, start, &mut producer, &shared);
            },
            move |e: cpal::Error| {
                if let Ok(mut slot) = errors.error.lock() {
                    slot.get_or_insert_with(|| describe(&e, "Mikrofon bermasalah"));
                }
            },
            None,
        )
        .map_err(|e| describe(&e, "Stream mikrofon gagal dibuat"))
}

fn describe(e: &cpal::Error, context: &str) -> String {
    match e.kind() {
        cpal::ErrorKind::PermissionDenied => {
            "Akses mikrofon ditolak. Izinkan aplikasi desktop memakai mikrofon di Pengaturan Privasi Windows.".into()
        }
        cpal::ErrorKind::DeviceNotAvailable => {
            "Mikrofon tidak tersedia atau terlepas. Pilih ulang di Pengaturan.".into()
        }
        _ => format!("{context}: {e}"),
    }
}

fn push_frames<T>(
    data: &[T],
    channels: usize,
    producer: &mut rtrb::Producer<f32>,
    overflow: &AtomicBool,
    level: &AtomicU32,
) -> f32
where
    T: Sample,
    f32: FromSample<T>,
{
    let mut peak = 0.0f32;
    let mut energy = 0.0;
    let frames = data.chunks_exact(channels);
    let count = frames.len();
    let mono_frames = frames.map(|frame| {
        let sum: f32 = frame.iter().map(|s| f32::from_sample(*s)).sum();
        let mono = sum / channels as f32;
        peak = peak.max(mono.abs());
        energy += mono * mono;
        mono
    });
    if let Ok(chunk) = producer.write_chunk_uninit(count) {
        chunk.fill_from_iter(mono_frames);
    } else {
        for mono in mono_frames {
            if producer.push(mono).is_err() {
                overflow.store(true, Ordering::Relaxed);
                return 0.0;
            }
        }
    }
    level.fetch_max(peak.min(1.0).to_bits(), Ordering::Relaxed);
    energy / count.max(1) as f32
}

pub fn take_level(level: &Meter) -> f32 {
    f32::from_bits(level.peak.swap(0, Ordering::Relaxed))
}

pub fn resample(samples: Vec<f32>, rate: u32) -> Result<Vec<f32>, String> {
    if rate == RATE || samples.is_empty() {
        return Ok(samples);
    }
    let len = samples.len();
    let mut resampler = Fft::<f32>::new(rate as usize, RATE as usize, 1024, 1, FixedSync::Input)
        .map_err(|e| format!("Resampler gagal dibuat: {e}"))?;
    let input =
        InterleavedOwned::new_from(samples, 1, len).map_err(|e| format!("Buffer resampling tidak valid: {e}"))?;
    resampler
        .process_all(&input, len, None)
        .map(InterleavedOwned::take_data)
        .map_err(|e| format!("Resampling gagal: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "memakai mikrofon default selama 15 detik; audio hanya di RAM"]
    fn microphone_capture_15_seconds() {
        let (tx, rx) = mpsc::channel();
        let capture = start(None, move |end| tx.send(end).unwrap()).unwrap();
        thread::sleep(Duration::from_secs(15));
        capture.stop();
        match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
            CaptureEnd::Done(recording) => {
                assert!(recording.captured >= Duration::from_secs(14));
                assert!(!recording.samples.is_empty());
            }
            CaptureEnd::Failed(e) => panic!("{e}"),
            CaptureEnd::Cancelled => panic!("capture dibatalkan"),
        }
    }

    #[test]
    #[ignore = "memakai mikrofon default; PCM hanya dihitung di RAM, tidak dikirim ke cloud"]
    fn microphone_stream_stop_and_cancel() {
        for millis in [50, 250, 1000] {
            let (sink, mut pcm) = tokio::sync::mpsc::channel(32);
            let (tx, rx) = mpsc::channel();
            let capture = start_stream(None, sink, move |end| {
                let _ = tx.send(end);
            })
            .unwrap();
            let started = Instant::now();
            thread::sleep(Duration::from_millis(millis));
            let elapsed = started.elapsed();
            capture.stop();
            let stopped = Instant::now();
            let CaptureEnd::Done(recording) = rx.recv_timeout(Duration::from_secs(2)).unwrap() else {
                panic!("stream capture failed")
            };
            assert!(stopped.elapsed() < Duration::from_secs(1));
            assert!(recording.samples.is_empty());
            assert!(recording.captured <= elapsed + Duration::from_nanos(MAX_TAIL_NS) + Duration::from_millis(50));
            let mut bytes = 0;
            while let Ok(chunk) = pcm.try_recv() {
                bytes += chunk.len();
            }
            let expected = (recording.captured.as_secs_f64() * f64::from(RATE)).round() as usize;
            assert!((bytes / 2).abs_diff(expected) <= 1);
            eprintln!(
                "stream stop={millis}ms captured={:?} PCM bytes={bytes}",
                recording.captured
            );
        }
        let (tx, rx) = mpsc::channel();
        let capture = start(None, move |end| {
            let _ = tx.send(end);
        })
        .unwrap();
        capture.cancel();
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            CaptureEnd::Cancelled
        ));
    }

    #[test]
    fn dropping_capture_cancels_and_joins() {
        let (signal, rx) = mpsc::channel();
        let done = Arc::new(AtomicBool::new(false));
        let thread_done = Arc::clone(&done);
        let capture = Capture {
            signal,
            level: Arc::new(Meter::default()),
            timeline: Arc::new(CaptureTimeline::new()),
            thread: Some(thread::spawn(move || {
                assert!(matches!(rx.recv().unwrap(), Signal::Cancel));
                thread_done.store(true, Ordering::SeqCst);
            })),
        };
        drop(capture);
        assert!(done.load(Ordering::SeqCst));
    }

    #[test]
    fn stop_keeps_delayed_pre_stop_frames_and_trims_later_frames() {
        let timeline = CaptureTimeline::new();
        let stop = 1_000_000_000;
        for rate in [16_000, 44_100, 48_000] {
            let frames = rate as usize / 10;
            assert_eq!(timeline.frames_before_stop(800_000_000, frames, rate, stop), frames);
            assert_eq!(timeline.frames_before_stop(950_000_000, frames, rate, stop), frames / 2);
            assert_eq!(timeline.frames_before_stop(stop, frames, rate, stop), 0);
            assert_eq!(timeline.frames_before_stop(stop + 10, frames, rate, stop), 0);
        }
        timeline.stop();
        let first = timeline.stop_ns.load(Ordering::SeqCst);
        timeline.stop();
        assert_eq!(first, timeline.stop_ns.load(Ordering::SeqCst));
    }

    #[test]
    fn cloud_capture_buffer_is_bounded_and_counts_full_session() {
        let rate = 48_000;
        let limit = rate as usize * 120;
        let (mut producer, mut consumer) = rtrb::RingBuffer::new(rate as usize * 2);
        let mut buffer = CaptureBuffer::new(rate, true);
        let capacity = buffer.samples.capacity();
        for _ in 0..1200 {
            for _ in 0..rate / 10 {
                producer.push(0.25).unwrap();
            }
            buffer.drain(&mut consumer, limit);
            assert_eq!(buffer.samples.len(), rate as usize / 10);
            buffer.samples.clear();
        }
        assert_eq!(buffer.total, limit);
        assert_eq!(buffer.samples.capacity(), capacity);
        producer.push(0.25).unwrap();
        buffer.drain(&mut consumer, limit);
        assert_eq!(buffer.total, limit);
        assert!(buffer.samples.is_empty());
    }

    #[test]
    fn mic_readiness_and_bounded_tail() {
        assert!(mic_ready(false, 0.0, 0));
        assert!(!mic_ready(true, 1e-9, 1_000_000_000));
        assert!(mic_ready(true, 1e-5, 1_000_000_000));
        assert!(mic_ready(true, 0.0, 2_500_000_000));
        let stop = 1_000_000_000;
        assert_eq!(tail_end(u64::MAX, 0), u64::MAX);
        assert_eq!(tail_end(stop, 0), stop);
        assert_eq!(tail_end(stop, stop + QUIET_NS), stop + QUIET_NS);
        assert_eq!(tail_end(stop, stop * 2), stop + MAX_TAIL_NS);
    }

    fn test_shared() -> Shared {
        Shared {
            overflow: AtomicBool::new(false),
            invalid_timestamp: AtomicBool::new(false),
            level: Arc::new(Meter::default()),
            error: Mutex::new(None),
            timeline: Arc::new(CaptureTimeline::new()),
        }
    }

    #[test]
    fn released_audio_preserves_active_tail_and_stops_before_next_phrase() {
        for (speech_end, expected) in [(0, 105), (105, 170), (150, 210), (500, 345)] {
            let shared = test_shared();
            shared.timeline.stop_ns.store(105_000_000, Ordering::SeqCst);
            let mut mic = MicInput {
                rate: RATE,
                channels: 1,
                bluetooth: false,
                first_audio: None,
                active_until: 0,
            };
            let (mut producer, consumer) = rtrb::RingBuffer::new(8000);
            let mut audio = vec![0.0f32; 8000];
            audio[..speech_end * 16].fill(0.2);
            audio[400 * 16..].fill(0.2);
            for (i, data) in audio.chunks(1600).enumerate() {
                mic.push(data, i as u64 * 100_000_000, &mut producer, &shared);
            }
            assert!(shared.level.ready.load(Ordering::Relaxed));
            assert!(shared.timeline.reached.load(Ordering::Acquire));
            assert_eq!(consumer.slots(), expected * 16);
        }
    }

    #[test]
    fn final_capture_errors_are_not_success() {
        let shared = test_shared();
        assert!(capture_error(&shared).is_none());
        *shared.error.lock().unwrap() = Some("device lost".into());
        assert_eq!(capture_error(&shared).as_deref(), Some("device lost"));
        shared.overflow.store(true, Ordering::Relaxed);
        assert!(capture_error(&shared).is_some());
    }

    fn run<T: Sample>(data: &[T], channels: usize, capacity: usize) -> (Vec<f32>, bool, f32)
    where
        f32: FromSample<T>,
    {
        let (mut p, mut c) = rtrb::RingBuffer::new(capacity);
        let overflow = AtomicBool::new(false);
        let level = Meter::default();
        push_frames(data, channels, &mut p, &overflow, &level.peak);
        let mut out = Vec::new();
        while let Ok(s) = c.pop() {
            out.push(s);
        }
        (out, overflow.load(Ordering::Relaxed), take_level(&level))
    }

    #[test]
    fn converts_signed_unsigned_and_downmixes() {
        let (out, overflow, peak) = run(&[i16::MAX, i16::MIN, 0, 0], 2, 8);
        assert!(!overflow);
        assert_eq!(out.len(), 2);
        assert!(out[0].abs() < 1e-3 && out[1] == 0.0);
        assert_eq!(peak, out[0].abs());

        let (out, ..) = run(&[u16::MAX, u16::MAX, 32768, 32768], 2, 8);
        assert!((out[0] - 1.0).abs() < 1e-3 && out[1].abs() < 1e-3);

        let (out, ..) = run(&[0u8, 128u8], 1, 8);
        assert!((out[0] + 1.0).abs() < 1e-6 && out[1].abs() < 1e-6);

        let (out, overflow, _) = run(&[0.1f32; 10], 1, 4);
        assert_eq!(out.len(), 4);
        assert!(overflow);
    }

    #[test]
    fn resampling_keeps_duration_and_tail() {
        let rate = 48_000;
        let input: Vec<f32> = (0..rate)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 0.5)
            .collect();
        let out = resample(input, rate).unwrap();
        assert_eq!(out.len(), RATE as usize);
        let tail = &out[out.len() - 160..];
        assert!(tail.iter().any(|s| s.abs() > 0.2), "tail hilang");
        let head = &out[..160];
        assert!(head.iter().any(|s| s.abs() > 0.2), "delay awal tidak dipotong");
        assert_eq!(resample(vec![0.5; 10], RATE).unwrap().len(), 10);
    }
}

struct StreamingPcm {
    fft: Fft<f32>,
    input: Vec<f32>,
    output: Vec<f32>,
    skip: usize,
    input_total: usize,
    output_total: usize,
    rate: u32,
    sink: tokio::sync::mpsc::Sender<Vec<u8>>,
}
impl StreamingPcm {
    fn new(rate: u32, sink: tokio::sync::mpsc::Sender<Vec<u8>>) -> Result<Self, String> {
        let fft = Fft::new(rate as usize, RATE as usize, 1024, 1, FixedSync::Input)
            .map_err(|_| "Resampler streaming gagal dibuat.".to_owned())?;
        let skip = fft.output_delay();
        Ok(Self {
            fft,
            input: vec![],
            output: vec![],
            skip,
            input_total: 0,
            output_total: 0,
            rate,
            sink,
        })
    }
    fn push(&mut self, samples: &[f32], end: bool) -> Result<(), String> {
        self.input.extend_from_slice(samples);
        self.input_total += samples.len();
        let target = (self.input_total as u64 * u64::from(RATE) / u64::from(self.rate)) as usize;
        loop {
            let n = self.fft.input_frames_next();
            if self.input.len() < n {
                if !end || self.output_total >= target {
                    break;
                }
                self.input.resize(n, 0.0);
            }
            let data: Vec<_> = self.input.drain(..n).collect();
            let input = InterleavedOwned::new_from(data, 1, n).map_err(|_| "Buffer PCM tidak valid.")?;
            let mut out = self
                .fft
                .process(&input, None)
                .map_err(|_| "Resampling streaming gagal.")?
                .take_data();
            let skip = self.skip.min(out.len());
            out.drain(..skip);
            self.skip -= skip;
            if end {
                out.truncate(target.saturating_sub(self.output_total));
            }
            self.output_total += out.len();
            self.output.extend(out);
            self.flush(false)?;
        }
        self.flush(end)
    }
    fn flush(&mut self, end: bool) -> Result<(), String> {
        while self.output.len() >= 1600 || (end && !self.output.is_empty()) {
            let n = self.output.len().min(1600);
            let pcm: Vec<u8> = self
                .output
                .drain(..n)
                .flat_map(|x| {
                    let x = if x.is_finite() { x.clamp(-1.0, 1.0) } else { 0.0 };
                    ((x * 32768.0).round().clamp(-32768.0, 32767.0) as i16).to_le_bytes()
                })
                .collect();
            self.sink
                .try_send(pcm)
                .map_err(|_| "Buffer cloud penuh atau koneksi terputus; rekaman dihentikan.".to_owned())?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn fixture_pcm(samples: &[f32], rate: u32) -> Vec<Vec<u8>> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(32);
    let mut resampler = StreamingPcm::new(rate, tx).unwrap();
    let mut chunks = Vec::new();
    for input in samples.chunks((rate / 50) as usize) {
        resampler.push(input, false).unwrap();
        while let Ok(pcm) = rx.try_recv() {
            chunks.push(pcm);
        }
    }
    resampler.push(&[], true).unwrap();
    while let Ok(pcm) = rx.try_recv() {
        chunks.push(pcm);
    }
    chunks
}

#[cfg(test)]
mod streaming_tests {
    use super::*;
    #[test]
    fn streaming_preserves_length_signal_and_tail() {
        for rate in [16000, 44100, 48000] {
            for len in [13, rate as usize + 137] {
                let samples: Vec<f32> = (0..len)
                    .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 0.5)
                    .collect();
                let chunks = fixture_pcm(&samples, rate);
                assert!(chunks.iter().all(|c| c.len() <= 3200 && c.len() % 2 == 0));
                let pcm: Vec<f32> = chunks
                    .concat()
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
                    .collect();
                assert_eq!(pcm.len(), len * 16000 / rate as usize);
                if len > rate as usize {
                    let expected = resample(samples, rate).unwrap();
                    let mse = pcm.iter().zip(&expected).map(|(a, b)| (a - b).powi(2)).sum::<f32>() / pcm.len() as f32;
                    assert!(mse < 0.00001, "rate={rate} mse={mse}");
                    assert!(pcm[pcm.len() - 160..].iter().any(|s| s.abs() > 0.2));
                }
            }
        }
    }
    #[test]
    fn streaming_backpressure_fails_without_silent_audio_loss() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut resampler = StreamingPcm::new(16000, tx).unwrap();
        assert!(resampler.push(&vec![0.5; 16000], true).is_err());
    }
}
