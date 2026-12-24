//! Streams a track from SoundCloud, decodes it (AAC in fragmented MP4, or MP3) and plays it
//! through ALSA.
//!
//! Network fetching runs on the tokio runtime and feeds a bounded channel; a dedicated
//! thread decodes from that channel and writes to the sound card, so a slow network only
//! ever starves the buffer and never blocks the rest of the receiver.
use crate::{
    ducking::{CHANNELS, Ducking, Gain},
    fmp4,
    soundcloud::{Codec, Stream},
};
use alsa::{
    Direction, ValueOr,
    pcm::{Access, Format, HwParams, PCM},
};
use bytes::Bytes;
use std::{
    io::{self, Read, Seek, SeekFrom},
    sync::{
        Arc,
        atomic::{AtomicU8, AtomicU64, Ordering},
        mpsc as std_mpsc,
    },
    time::{Duration, Instant},
};
use symphonia::core::{
    audio::{Channels, SampleBuffer},
    codecs::{CODEC_TYPE_AAC, CODEC_TYPE_NULL, CodecParameters, Decoder, DecoderOptions},
    errors::Error as DecodeError,
    formats::{FormatOptions, FormatReader, Packet},
    io::{MediaSource, MediaSourceStream},
    meta::MetadataOptions,
    probe::Hint,
};
use tokio::sync::mpsc;

pub const IDLE: u8 = 0;
pub const PLAYING: u8 = 1;
pub const PAUSED: u8 = 2;
const STALL: Duration = Duration::from_secs(20);
/// After a track ends the sound device stays open, fed with silence, this long: the next
/// track then follows without closing and reopening it, which clicks on some stations.
const KEEP_OPEN: Duration = Duration::from_secs(3);
/// Each track (and playback after a pause) fades in over this many milliseconds, so a start
/// in the middle of a waveform does not click.
const FADE_IN_MS: u32 = 20;

#[derive(Debug)]
pub enum Event {
    Started(u64),
    Ended(u64),
    Failed(u64, String),
}

pub struct Shared {
    pub state: AtomicU8,
    pub position_ms: AtomicU64,
    /// The only track generation allowed to keep reading; a newer one aborts blocked reads.
    generation: AtomicU64,
}

enum Command {
    /// Generation, source, and how much of the start to skip (ms).
    Play(u64, ChannelSource, u64),
    /// Skip this much further into the current track (ms).
    Skip(u64),
    Pause,
    Resume,
    Stop,
}

pub struct Player {
    commands: std_mpsc::Sender<Command>,
    pub shared: Arc<Shared>,
}
impl Player {
    pub fn spawn(device: String, ducking: Arc<Ducking>) -> (Self, mpsc::UnboundedReceiver<Event>) {
        let (commands, receiver) = std_mpsc::channel();
        let (events, event_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            state: AtomicU8::new(IDLE),
            position_ms: AtomicU64::new(0),
            generation: AtomicU64::new(0),
        });
        let worker = Worker {
            receiver,
            events,
            shared: shared.clone(),
            device,
            ducking,
        };
        std::thread::Builder::new()
            .name("soundiya-audio".into())
            .stack_size(256 * 1024)
            .spawn(move || worker.run())
            .expect("audio thread");
        (Self { commands, shared }, event_rx)
    }
    /// Starts a new generation, which cancels everything still loading for older ones.
    pub fn begin(&self) -> u64 {
        self.shared.generation.fetch_add(1, Ordering::AcqRel) + 1
    }
    /// Starts downloading `stream` for `generation`; the result is handed to [`Player::play`].
    pub fn open(&self, generation: u64, http: reqwest::Client, stream: Stream) -> ChannelSource {
        spawn_fetch(http, stream, generation, self.shared.clone())
    }
    /// Plays `source`, silently skipping its first `from_ms` milliseconds.
    pub fn play_from(&self, generation: u64, source: ChannelSource, from_ms: u64) {
        let _ = self.commands.send(Command::Play(generation, source, from_ms));
    }
    /// Jumps forward in the current track by decoding and dropping `ms` of audio.
    pub fn skip(&self, ms: u64) {
        let _ = self.commands.send(Command::Skip(ms));
    }
    pub fn pause(&self) {
        let _ = self.commands.send(Command::Pause);
    }
    pub fn resume(&self) {
        let _ = self.commands.send(Command::Resume);
    }
    pub fn stop(&self) {
        self.begin();
        let _ = self.commands.send(Command::Stop);
    }
    /// True while `generation` has not been superseded or stopped.
    pub fn is_current(&self, generation: u64) -> bool {
        self.shared.generation.load(Ordering::Acquire) == generation
    }
    pub fn state(&self) -> u8 {
        self.shared.state.load(Ordering::Acquire)
    }
}

/// Bytes arriving from the network, presented to the decoder as a plain stream.
pub struct ChannelSource {
    receiver: mpsc::Receiver<io::Result<Bytes>>,
    pending: Bytes,
    generation: u64,
    shared: Arc<Shared>,
    codec: Codec,
}
impl Read for ChannelSource {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if !self.pending.is_empty() {
                let n = out.len().min(self.pending.len());
                out[..n].copy_from_slice(&self.pending.split_to(n));
                return Ok(n);
            }
            match self.receiver.try_recv() {
                Ok(Ok(bytes)) => self.pending = bytes,
                Ok(Err(e)) => return Err(e),
                Err(mpsc::error::TryRecvError::Disconnected) => return Ok(0),
                Err(mpsc::error::TryRecvError::Empty) => {
                    if self.shared.generation.load(Ordering::Acquire) != self.generation {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
}
impl Seek for ChannelSource {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Err(io::ErrorKind::Unsupported.into())
    }
}
impl MediaSource for ChannelSource {
    fn is_seekable(&self) -> bool {
        false
    }
    fn byte_len(&self) -> Option<u64> {
        None
    }
}

fn spawn_fetch(
    http: reqwest::Client,
    stream: Stream,
    generation: u64,
    shared: Arc<Shared>,
) -> ChannelSource {
    let (sender, receiver) = mpsc::channel(24);
    let codec = stream.codec;
    tokio::spawn(async move {
        let result = if stream.hls {
            fetch_hls(&http, &stream.url, &sender).await
        } else {
            fetch(&http, &stream.url, &sender).await
        };
        if let Err(e) = result {
            let _ = sender.send(Err(io::Error::other(e))).await;
        }
    });
    ChannelSource {
        receiver,
        pending: Bytes::new(),
        generation,
        shared,
        codec,
    }
}

async fn fetch(
    http: &reqwest::Client,
    url: &str,
    sender: &mpsc::Sender<io::Result<Bytes>>,
) -> Result<(), String> {
    const MAX_RETRIES: u32 = 4;
    let mut sent_bytes: u64 = 0;
    let mut attempt: u32 = 0;

    'outer: loop {
        if sender.is_closed() {
            return Ok(());
        }
        let mut req = http.get(url);
        if sent_bytes > 0 {
            req = req.header("Range", format!("bytes={sent_bytes}-"));
        }
        let response = match tokio::time::timeout(STALL, req.send()).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) if attempt < MAX_RETRIES => {
                attempt += 1;
                let backoff = Duration::from_millis(300 * (1u64 << (attempt - 1)));
                log::warn!("audio connect retry {attempt}/{MAX_RETRIES} (offset {sent_bytes}): {e}");
                tokio::time::sleep(backoff).await;
                continue 'outer;
            }
            Ok(Err(e)) => return Err(format!("audio download: {e}")),
            Err(_) if attempt < MAX_RETRIES => {
                attempt += 1;
                let backoff = Duration::from_millis(300 * (1u64 << (attempt - 1)));
                log::warn!("audio connect timeout retry {attempt}/{MAX_RETRIES} (offset {sent_bytes})");
                tokio::time::sleep(backoff).await;
                continue 'outer;
            }
            Err(_) => return Err("audio download: no answer from the server".to_owned()),
        };

        let status = response.status();
        // 416 Range Not Satisfiable means we already have the entire object.
        if sent_bytes > 0 && status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            return Ok(());
        }
        if !status.is_success() {
            if (status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS)
                && attempt < MAX_RETRIES
            {
                attempt += 1;
                let backoff = Duration::from_millis(300 * (1u64 << (attempt - 1)));
                log::warn!("audio HTTP {status} retry {attempt}/{MAX_RETRIES}");
                tokio::time::sleep(backoff).await;
                continue 'outer;
            }
            return Err(format!("audio download: HTTP {status}"));
        }

        // If the server ignored Range and returned 200 OK, skip bytes we already delivered.
        let mut to_skip: u64 = if sent_bytes > 0 && status == reqwest::StatusCode::OK {
            sent_bytes
        } else {
            0
        };

        let mut response = response;
        loop {
            match tokio::time::timeout(STALL, response.chunk()).await {
                Ok(Ok(Some(mut bytes))) => {
                    if to_skip > 0 {
                        if (bytes.len() as u64) <= to_skip {
                            to_skip -= bytes.len() as u64;
                            continue;
                        }
                        bytes = bytes.slice(to_skip as usize..);
                        to_skip = 0;
                    }
                    let n = bytes.len() as u64;
                    if sender.send(Ok(bytes)).await.is_err() {
                        return Ok(());
                    }
                    sent_bytes += n;
                    // Successful progress resets retry budget so long streams survive multiple blips.
                    attempt = 0;
                }
                Ok(Ok(None)) => return Ok(()),
                Ok(Err(e)) if attempt < MAX_RETRIES => {
                    attempt += 1;
                    let backoff = Duration::from_millis(300 * (1u64 << (attempt - 1)));
                    log::warn!("audio chunk retry {attempt}/{MAX_RETRIES} (offset {sent_bytes}): {e}");
                    tokio::time::sleep(backoff).await;
                    continue 'outer;
                }
                Ok(Err(e)) => return Err(format!("audio download: {e}")),
                Err(_) if attempt < MAX_RETRIES => {
                    attempt += 1;
                    let backoff = Duration::from_millis(300 * (1u64 << (attempt - 1)));
                    log::warn!("audio stall retry {attempt}/{MAX_RETRIES} (offset {sent_bytes})");
                    tokio::time::sleep(backoff).await;
                    continue 'outer;
                }
                Err(_) => return Err("audio download stalled".into()),
            }
        }
    }
}

async fn fetch_hls(
    http: &reqwest::Client,
    url: &str,
    sender: &mpsc::Sender<io::Result<Bytes>>,
) -> Result<(), String> {
    let mut playlist = None;
    let mut last_err = String::new();
    for attempt in 0..3u32 {
        match tokio::time::timeout(STALL, async {
            http.get(url).send().await?.error_for_status()?.text().await
        })
        .await
        {
            Ok(Ok(text)) => {
                playlist = Some(text);
                break;
            }
            Ok(Err(e)) => last_err = e.to_string(),
            Err(_) => last_err = "audio playlist: no answer from the server".to_owned(),
        }
        if attempt < 2 {
            tokio::time::sleep(Duration::from_millis(300 * (1u64 << attempt))).await;
        }
    }
    let playlist = playlist.ok_or(last_err)?;
    let base = &url[..url.rfind('/').map_or(0, |i| i + 1)];
    let (init, segments) = playlist_parts(&playlist, base);
    // The init segment comes first so the decoder sees one continuous fMP4 stream.
    for part in init.into_iter().chain(segments) {
        if sender.is_closed() {
            return Ok(());
        }
        fetch(http, &part, sender).await?;
    }
    Ok(())
}

/// The init segment (`#EXT-X-MAP`, fragmented MP4 only) and the media segments, as absolute URLs.
fn playlist_parts(playlist: &str, base: &str) -> (Option<String>, Vec<String>) {
    let absolute = |l: &str| {
        if l.starts_with("http") {
            l.to_owned()
        } else {
            format!("{base}{l}")
        }
    };
    let init = playlist.lines().find_map(|l| {
        let rest = l.trim().strip_prefix("#EXT-X-MAP:")?;
        let uri = &rest[rest.find("URI=\"")? + 5..];
        Some(absolute(&uri[..uri.find('"')?]))
    });
    let segments = playlist
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(absolute)
        .collect();
    (init, segments)
}

/// Plays a quiet one-second 440 Hz tone through the same output path as music, which proves the
/// sound card, its sample rate and the ALSA setup work independently of the network.
pub fn tone(device: &str) -> Result<(), String> {
    let mut output = Output::open(device, 44_100)?;
    let samples: Vec<i16> = (0..output.rate)
        .flat_map(|n| {
            let phase = f64::from(n) * 440.0 * std::f64::consts::TAU / f64::from(output.rate);
            let fade = (f64::from(n) / 2000.0).min(f64::from(output.rate - n) / 2000.0).min(1.0);
            let value = (phase.sin() * 2500.0 * fade) as i16;
            [value, value]
        })
        .collect();
    output.write(&samples)?;
    output.pcm.drain().map_err(|e| format!("audio: {e}"))
}

/// Downloads and decodes the first couple of seconds without touching the sound card; used by
/// `soundiya check` to prove that the whole pipeline works. Returns (sample rate, frames).
pub async fn probe(http: reqwest::Client, stream: Stream) -> Result<(u32, usize), String> {
    let shared = Arc::new(Shared {
        state: AtomicU8::new(IDLE),
        position_ms: AtomicU64::new(0),
        generation: AtomicU64::new(1),
    });
    let source = spawn_fetch(http, stream, 1, shared);
    tokio::task::spawn_blocking(move || {
        let (mut demux, mut decoder) = Demux::open(source)?;
        let (mut frames, mut rate) = (0usize, 0u32);
        while frames < 88_200 {
            let Some(packet) = demux.next()? else {
                break;
            };
            match decoder.decode(&packet) {
                Ok(decoded) => {
                    rate = decoded.spec().rate;
                    frames += decoded.frames();
                }
                Err(DecodeError::DecodeError(_)) => {}
                Err(e) => return Err(format!("decode: {e}")),
            }
        }
        if frames == 0 {
            return Err("no audio decoded".into());
        }
        Ok((rate, frames))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Duration of `frames` audio frames at `rate`, in microseconds (exact enough not to drift
/// over a long skip, unlike whole milliseconds per 23 ms AAC frame).
fn frames_to_us(frames: u64, rate: u32) -> u64 {
    frames * 1_000_000 / u64::from(rate.max(1))
}

/// Folds any channel layout down to interleaved stereo.
fn to_stereo(samples: &[i16], channels: usize, out: &mut Vec<i16>) {
    out.clear();
    match channels {
        2 => out.extend_from_slice(samples),
        1 => out.extend(samples.iter().flat_map(|s| [*s, *s])),
        n => out.extend(samples.chunks_exact(n).flat_map(|f| [f[0], f[1]])),
    }
}

/// Streaming linear-interpolation resampler for the rare track whose rate the card refuses.
struct Resampler {
    step: f64,
    pos: f64,
    last: [i16; 2],
}
impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        Self {
            step: f64::from(from) / f64::from(to),
            pos: 0.0,
            last: [0; 2],
        }
    }
    fn process(&mut self, input: &[i16], out: &mut Vec<i16>) {
        let frames = input.len() / CHANNELS;
        if frames == 0 {
            return;
        }
        let frame = |i: isize, last: [i16; 2]| -> [f64; 2] {
            if i < 0 {
                [f64::from(last[0]), f64::from(last[1])]
            } else {
                let i = i as usize * CHANNELS;
                [f64::from(input[i]), f64::from(input[i + 1])]
            }
        };
        while self.pos < (frames - 1) as f64 {
            let index = self.pos.floor();
            let fraction = self.pos - index;
            let a = frame(index as isize, self.last);
            let b = frame(index as isize + 1, self.last);
            for channel in 0..CHANNELS {
                out.push((a[channel] + (b[channel] - a[channel]) * fraction) as i16);
            }
            self.pos += self.step;
        }
        self.pos -= frames as f64;
        self.last = [input[(frames - 1) * CHANNELS], input[(frames - 1) * CHANNELS + 1]];
    }
}

struct Output {
    pcm: PCM,
    rate: u32,
    /// The rate the device was opened for; another track at this rate can reuse it.
    track_rate: u32,
    frames: u64,
    resampler: Option<Resampler>,
}
impl Output {
    fn open(device: &str, track_rate: u32) -> Result<Self, String> {
        let pcm = PCM::new(device, Direction::Playback, false)
            .map_err(|e| format!("audio device {device}: {e}"))?;
        let rate = {
            let err = |e: alsa::Error| format!("audio device {device}: {e}");
            let mut hw = HwParams::any(&pcm).map_err(err)?;
            hw.set_access(Access::RWInterleaved).map_err(err)?;
            hw.set_format(Format::s16()).map_err(err)?;
            hw.set_channels(CHANNELS as u32).map_err(err)?;
            hw.set_rate(track_rate, ValueOr::Nearest).map_err(err)?;
            // Half a second of buffer; if the card objects, keep its defaults.
            let working = hw.clone();
            if hw
                .set_buffer_size_near((track_rate / 2) as alsa::pcm::Frames)
                .is_err()
            {
                hw = working;
            }
            pcm.hw_params(&hw).map_err(err)?;
            hw.get_rate().map_err(err)?
        };
        Ok(Self {
            pcm,
            rate,
            track_rate,
            frames: 0,
            resampler: (rate != track_rate).then(|| Resampler::new(track_rate, rate)),
        })
    }
    fn write(&mut self, mut data: &[i16]) -> Result<(), String> {
        let io = self.pcm.io_i16().map_err(|e| format!("audio: {e}"))?;
        while !data.is_empty() {
            match io.writei(data) {
                Ok(frames) => {
                    self.frames += frames as u64;
                    data = &data[frames * CHANNELS..];
                }
                Err(e) => self
                    .pcm
                    .try_recover(e, true)
                    .map_err(|e| format!("audio write: {e}"))?,
            }
        }
        Ok(())
    }
}

/// Compressed packets from either container, plus the decoder that understands them.
enum Demux {
    Mp3 {
        format: Box<dyn FormatReader>,
        track_id: u32,
    },
    Aac {
        reader: fmp4::Reader<ChannelSource>,
        timestamp: u64,
    },
}
impl Demux {
    fn open(source: ChannelSource) -> Result<(Self, Box<dyn Decoder>), String> {
        let codecs = symphonia::default::get_codecs();
        match source.codec {
            Codec::Mp3 => {
                let stream = MediaSourceStream::new(Box::new(source), Default::default());
                let mut hint = Hint::new();
                hint.with_extension("mp3");
                let probed = symphonia::default::get_probe()
                    .format(&hint, stream, &FormatOptions::default(), &MetadataOptions::default())
                    .map_err(|e| format!("unsupported audio: {e}"))?;
                let format = probed.format;
                let track = format
                    .tracks()
                    .iter()
                    .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
                    .ok_or("no audio track")?;
                let track_id = track.id;
                let decoder = codecs
                    .make(&track.codec_params, &DecoderOptions::default())
                    .map_err(|e| format!("decoder: {e}"))?;
                Ok((Self::Mp3 { format, track_id }, decoder))
            }
            Codec::Aac => {
                let mut reader = fmp4::Reader::new(source);
                let config = reader.read_init().map_err(|e| format!("stream: {e}"))?;
                let channels = if config.channels == 1 {
                    Channels::FRONT_LEFT
                } else {
                    Channels::FRONT_LEFT | Channels::FRONT_RIGHT
                };
                let mut params = CodecParameters::new();
                params
                    .for_codec(CODEC_TYPE_AAC)
                    .with_sample_rate(config.sample_rate)
                    .with_channels(channels)
                    .with_extra_data(config.asc.into_boxed_slice());
                let decoder = codecs
                    .make(&params, &DecoderOptions::default())
                    .map_err(|e| format!("decoder: {e}"))?;
                Ok((Self::Aac { reader, timestamp: 0 }, decoder))
            }
        }
    }
    /// `None` once the stream has ended normally.
    fn next(&mut self) -> Result<Option<Packet>, String> {
        match self {
            Self::Mp3 { format, track_id } => loop {
                match format.next_packet() {
                    Ok(packet) if packet.track_id() == *track_id => return Ok(Some(packet)),
                    Ok(_) => {}
                    Err(DecodeError::IoError(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                        return Ok(None);
                    }
                    Err(e) => return Err(format!("stream: {e}")),
                }
            },
            Self::Aac { reader, timestamp } => match reader.next_sample() {
                Ok(Some(frame)) => {
                    let packet = Packet::new_from_slice(0, *timestamp, 1024, &frame);
                    *timestamp += 1024;
                    Ok(Some(packet))
                }
                Ok(None) => Ok(None),
                Err(e) => Err(format!("stream: {e}")),
            },
        }
    }
}

/// A linear ramp from silence over the first `FADE_IN_MS` of a track.
struct FadeIn {
    done: u32,
}
impl FadeIn {
    fn new() -> Self {
        Self { done: 0 }
    }
    fn apply(&mut self, samples: &mut [i16], rate: u32) {
        let total = (rate * FADE_IN_MS / 1000).max(1);
        for frame in samples.chunks_exact_mut(CHANNELS) {
            if self.done >= total {
                return;
            }
            let factor = f64::from(self.done) / f64::from(total);
            for sample in frame {
                *sample = (f64::from(*sample) * factor) as i16;
            }
            self.done += 1;
        }
    }
}

enum Outcome {
    Ended,
    Stopped,
    Replace(u64, ChannelSource, u64),
}
struct Worker {
    receiver: std_mpsc::Receiver<Command>,
    events: mpsc::UnboundedSender<Event>,
    shared: Arc<Shared>,
    device: String,
    ducking: Arc<Ducking>,
}
impl Worker {
    fn run(self) {
        // Open across tracks; closed on stop, on an error and when nothing follows a track.
        let mut output: Option<Output> = None;
        let mut next = None;
        loop {
            let (generation, source, from_ms) = match next.take() {
                Some(job) => job,
                None => match self.between_tracks(&mut output) {
                    Some(job) => job,
                    None => return,
                },
            };
            let result = self.track(generation, source, from_ms, &mut output);
            self.shared.state.store(IDLE, Ordering::Release);
            match result {
                Ok(Outcome::Ended) => {
                    let _ = self.events.send(Event::Ended(generation));
                }
                Ok(Outcome::Stopped) => output = None,
                Ok(Outcome::Replace(generation, source, from_ms)) => {
                    // The rest of the old track still in the device buffer goes at once.
                    if let Some(out) = &output {
                        let _ = out.pcm.drop();
                        let _ = out.pcm.prepare();
                    }
                    next = Some((generation, source, from_ms));
                }
                // Whatever went wrong after the track was replaced is not an error.
                Err(_) if self.shared.generation.load(Ordering::Acquire) != generation => output = None,
                Err(e) => {
                    output = None;
                    let _ = self.events.send(Event::Failed(generation, e));
                }
            }
        }
    }

    /// Waits for the next track. While the device is open it is kept fed with silence for
    /// up to `KEEP_OPEN`, then drained and closed. `None` once the player is gone.
    fn between_tracks(&self, output: &mut Option<Output>) -> Option<(u64, ChannelSource, u64)> {
        let since = Instant::now();
        while let Some(out) = output.as_mut() {
            match self.receiver.try_recv() {
                Ok(Command::Play(g, s, from)) => return Some((g, s, from)),
                Ok(Command::Stop) => *output = None,
                Ok(_) | Err(std_mpsc::TryRecvError::Empty) => {
                    if since.elapsed() >= KEEP_OPEN {
                        let _ = out.pcm.drain();
                        *output = None;
                    // Blocks while the buffer is full, which paces this loop.
                    } else if out.write(&vec![0; (out.rate / 100) as usize * CHANNELS]).is_err() {
                        *output = None;
                    }
                }
                Err(std_mpsc::TryRecvError::Disconnected) => return None,
            }
        }
        loop {
            match self.receiver.recv() {
                Ok(Command::Play(g, s, from)) => return Some((g, s, from)),
                Ok(_) => {}
                Err(_) => return None,
            }
        }
    }

    /// Waits out a pause; returns what to do next if playback does not simply continue.
    fn paused(&self, output: &Option<Output>, skip_us: &mut u64) -> Option<Outcome> {
        if let Some(out) = output {
            let _ = out.pcm.drop();
        }
        self.shared.state.store(PAUSED, Ordering::Release);
        loop {
            match self.receiver.recv() {
                Ok(Command::Resume) => {
                    if let Some(out) = output {
                        let _ = out.pcm.prepare();
                    }
                    self.shared.state.store(PLAYING, Ordering::Release);
                    return None;
                }
                Ok(Command::Play(g, s, from)) => return Some(Outcome::Replace(g, s, from)),
                Ok(Command::Skip(ms)) => *skip_us += ms * 1000,
                Ok(Command::Stop) | Err(_) => return Some(Outcome::Stopped),
                Ok(Command::Pause) => {}
            }
        }
    }

    fn track(
        &self,
        generation: u64,
        source: ChannelSource,
        from_ms: u64,
        output: &mut Option<Output>,
    ) -> Result<Outcome, String> {
        let (mut demux, mut decoder) = Demux::open(source)?;
        // Audio still to drop before playing (a seek), and audio dropped so far, in µs.
        let mut skip_us = from_ms * 1000;
        let mut skipped_us: u64 = 0;
        self.shared.position_ms.store(from_ms, Ordering::Relaxed);
        if let Some(out) = output.as_mut() {
            out.frames = 0; // the position counts from this track's start
        }
        let mut fade = FadeIn::new();
        let mut gain = Gain::new();
        let mut stereo: Vec<i16> = Vec::new();
        let mut resampled: Vec<i16> = Vec::new();
        let mut samples: Option<SampleBuffer<i16>> = None;
        loop {
            match self.receiver.try_recv() {
                Ok(Command::Stop) => return Ok(Outcome::Stopped),
                Ok(Command::Play(g, s, from)) => return Ok(Outcome::Replace(g, s, from)),
                Ok(Command::Skip(ms)) => skip_us += ms * 1000,
                Ok(Command::Pause) => {
                    if let Some(outcome) = self.paused(output, &mut skip_us) {
                        return Ok(outcome);
                    }
                    fade = FadeIn::new();
                }
                Ok(Command::Resume) | Err(std_mpsc::TryRecvError::Empty) => {}
                Err(std_mpsc::TryRecvError::Disconnected) => return Ok(Outcome::Stopped),
            }
            let Some(packet) = demux.next()? else {
                break;
            };
            let decoded = match decoder.decode(&packet) {
                Ok(d) => d,
                Err(DecodeError::DecodeError(_)) => continue,
                Err(e) => return Err(format!("decode: {e}")),
            };
            let spec = *decoded.spec();
            if skip_us > 0 {
                let us = frames_to_us(decoded.frames() as u64, spec.rate);
                skip_us = skip_us.saturating_sub(us);
                skipped_us += us;
                let played_ms = output.as_ref().map_or(0, |o| o.frames * 1000 / u64::from(o.rate));
                self.shared.position_ms.store(skipped_us / 1000 + played_ms, Ordering::Relaxed);
                continue;
            }
            let buffer =
                samples.get_or_insert_with(|| SampleBuffer::new(decoded.capacity() as u64, spec));
            buffer.copy_interleaved_ref(decoded);
            to_stereo(buffer.samples(), spec.channels.count().max(1), &mut stereo);
            if output.as_ref().is_some_and(|o| o.track_rate != spec.rate) {
                *output = None; // another rate: reopen
            }
            if output.is_none() {
                *output = Some(Output::open(&self.device, spec.rate)?);
            }
            let out = output.as_mut().unwrap();
            let data: &mut [i16] = match out.resampler.as_mut() {
                Some(resampler) => {
                    resampled.clear();
                    resampler.process(&stereo, &mut resampled);
                    &mut resampled
                }
                None => &mut stereo,
            };
            gain.apply_i16(data, self.ducking.active());
            fade.apply(data, out.rate);
            out.write(data)?;
            if self.shared.state.swap(PLAYING, Ordering::AcqRel) == IDLE {
                let _ = self.events.send(Event::Started(generation));
            }
            self.shared.position_ms.store(
                skipped_us / 1000 + out.frames * 1000 / u64::from(out.rate),
                Ordering::Relaxed,
            );
        }
        // No drain: the device stays open for the next track (see `between_tracks`).
        Ok(Outcome::Ended)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tracks_fade_in_from_silence() {
        let mut fade = FadeIn::new();
        // 20 ms at 1 kHz is 20 frames; feed 30 stereo frames of full scale.
        let mut data = [i16::MAX; 30 * CHANNELS];
        fade.apply(&mut data[..10 * CHANNELS], 1000);
        fade.apply(&mut data[10 * CHANNELS..], 1000);
        assert_eq!(data[0], 0);
        assert!(data[10 * CHANNELS] > data[5 * CHANNELS] && data[10 * CHANNELS] < i16::MAX);
        assert_eq!(&data[20 * CHANNELS..], &[i16::MAX; 10 * CHANNELS][..]);
    }
    #[test]
    fn hls_playlists_yield_absolute_init_and_segment_urls() {
        let playlist = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"init.mp4?sig=1\"\n#EXTINF:10,\ndata000.m4s?sig=1\n#EXTINF:10,\nhttps://cdn/x/data001.m4s\n#EXT-X-ENDLIST\n";
        let (init, segments) = playlist_parts(playlist, "https://cdn/base/");
        assert_eq!(init.as_deref(), Some("https://cdn/base/init.mp4?sig=1"));
        assert_eq!(
            segments,
            ["https://cdn/base/data000.m4s?sig=1", "https://cdn/x/data001.m4s"]
        );
        assert_eq!(playlist_parts("#EXTM3U\nseg.mp3\n", "b/").0, None);
    }
    #[test]
    fn skip_durations_do_not_drift() {
        assert_eq!(frames_to_us(44_100, 44_100), 1_000_000);
        // 20 s of AAC frames (1024 samples) adds up to 20 s within one frame.
        let frames = 20 * 44_100 / 1024;
        let total: u64 = (0..frames).map(|_| frames_to_us(1024, 44_100)).sum();
        assert!(20_000_000 - total < 24_000, "{total}");
        assert_eq!(frames_to_us(1, 0), 1_000_000);
    }
    #[test]
    fn channel_layouts_become_stereo() {
        let mut out = Vec::new();
        to_stereo(&[1, 2, 3], 1, &mut out);
        assert_eq!(out, [1, 1, 2, 2, 3, 3]);
        to_stereo(&[1, 2, 3, 4], 2, &mut out);
        assert_eq!(out, [1, 2, 3, 4]);
        to_stereo(&[1, 2, 9, 3, 4, 9], 3, &mut out);
        assert_eq!(out, [1, 2, 3, 4]);
    }
    #[test]
    fn resampling_scales_length_and_is_independent_of_chunking() {
        let input: Vec<i16> = (0..4800).flat_map(|i| [i as i16, -(i as i16)]).collect();
        let mut whole = Vec::new();
        Resampler::new(48_000, 44_100).process(&input, &mut whole);
        let expected = 4800.0 * 44_100.0 / 48_000.0;
        assert!((whole.len() as f64 / 2.0 - expected).abs() < 3.0);
        let mut split = Vec::new();
        let mut resampler = Resampler::new(48_000, 44_100);
        for chunk in input.chunks(2 * 576) {
            resampler.process(chunk, &mut split);
        }
        let common = whole.len().min(split.len());
        assert!(common > 4000);
        // Float rounding may differ by one step at chunk edges, never more.
        assert!(
            whole[..common - 4]
                .iter()
                .zip(&split[..common - 4])
                .all(|(a, b)| (i32::from(*a) - i32::from(*b)).abs() <= 1)
        );
    }
}
