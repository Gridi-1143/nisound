use libpulse_binding as pulse;
use pulse::context::{Context, FlagSet as ContextFlagSet};
use pulse::mainloop::standard::{IterateResult, Mainloop};
use pulse::proplist::Proplist;
use pulse::sample::{Format, Spec};
use pulse::stream::Direction;
use libpulse_simple_binding::Simple;
use crate::sym_decoder::SymDecoder;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub struct PulseSink {
    stop_flag: Arc<AtomicBool>,
    finished_flag: Arc<AtomicBool>,
    pub is_enabled: Arc<AtomicBool>,
    pub is_paused: Arc<AtomicBool>,
    pub is_looping: Arc<AtomicBool>,
    pub progress_frames: Arc<AtomicU64>,
    pub volume: Arc<AtomicU32>,
    pub is_mic: bool,
    format: OnceLock<PlaybackFormat>,
}

struct PlaybackFormat {
    sample_rate: u32,
    duration_secs: Option<f64>,
}

struct SeekRequest {
    frame: u64,
    outputs: [bool; 2],
}

struct SeekPosition {
    decoder: SymDecoder,
    frame: u64,
}

#[derive(Default)]
struct SeekState {
    request: Option<SeekRequest>,
    target_frame: Option<u64>,
    preparing: bool,
    ready: [Option<SeekPosition>; 2],
    outputs_pending: usize,
    closed: bool,
}

impl SeekState {
    fn busy(&self) -> bool {
        self.preparing || self.request.is_some() || self.outputs_pending > 0
    }

    fn queue(&mut self, request: SeekRequest) {
        self.target_frame = Some(request.frame);
        self.request = Some(request);
    }

    fn applied(&mut self) {
        if !self.closed {
            self.outputs_pending -= 1;
            if !self.busy() {
                self.target_frame = None;
            }
        }
    }
}

struct Playback {
    data: OnceLock<Arc<[u8]>>,
    extension: Option<String>,
    seek: Mutex<SeekState>,
    stop: Arc<AtomicBool>,
    starting: AtomicBool,
}

impl Playback {
    fn decoder(&self) -> Result<SymDecoder, symphonia::core::errors::Error> {
        let data = self.data.get().expect("playback file must be loaded before decoding");
        SymDecoder::new(data.clone(), self.extension.as_deref())
    }

    fn prepare_seek(
        &self,
        request: SeekRequest,
    ) -> Result<[Option<SeekPosition>; 2], symphonia::core::errors::Error> {
        let mut ready = [None, None];
        for (position, enabled) in ready.iter_mut().zip(request.outputs) {
            if enabled {
                let mut decoder = self.decoder()?;
                let frame = decoder.seek_to_frame(request.frame)?;
                *position = Some(SeekPosition { decoder, frame });
            }
        }
        Ok(ready)
    }
}

impl PulseSink {
    fn new(stop_flag: Arc<AtomicBool>, volume: f32, is_mic: bool, enabled: bool) -> Self {
        Self {
            stop_flag,
            finished_flag: Arc::default(),
            is_enabled: Arc::new(AtomicBool::new(enabled)),
            is_paused: Arc::default(),
            is_looping: Arc::default(),
            progress_frames: Arc::default(),
            volume: Arc::new(AtomicU32::new(volume.to_bits())),
            is_mic,
            format: OnceLock::new(),
        }
    }

    pub fn empty(&self) -> bool {
        self.finished_flag.load(Ordering::Relaxed)
    }
}

pub struct ActiveSound {
    pub play_id: Uuid,
    pub sound_id: Uuid,
    pub name: String,
    pub sinks: [Arc<PulseSink>; 2],
    playback: Arc<Playback>,
}

impl ActiveSound {
    fn timeline_sink(&self) -> Option<(&PulseSink, &PlaybackFormat)> {
        self.sinks.iter().find_map(|sink| {
            (!sink.empty()).then_some(())?;
            Some((sink.as_ref(), sink.format.get()?))
        })
    }

    pub fn starting(&self) -> bool {
        self.playback.starting.load(Ordering::Acquire)
    }

    pub fn duration_secs(&self) -> Option<f64> {
        self.timeline_sink()?.1.duration_secs
    }

    pub fn timeline_position(&self) -> (f64, bool) {
        let Some((sink, format)) = self.timeline_sink() else {
            return (0.0, false);
        };
        let seek = self.playback.seek.lock().unwrap();
        let frame = seek.target_frame.unwrap_or_else(|| sink.progress_frames.load(Ordering::Relaxed));
        (frame as f64 / f64::from(format.sample_rate), !seek.closed && !self.starting())
    }
}

impl Drop for ActiveSound {
    fn drop(&mut self) {
        self.playback.stop.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Debug)]
pub struct QueueItem {
    pub queue_id: Uuid,
    pub sound_id: Uuid,
    pub name: String,
    pub path: PathBuf,
    pub headphones: bool,
    pub mic: bool,
    pub default_headphone_device: String,
    pub default_mic_sink: String,
}

pub struct AudioEngine {
    pub active_sounds: Arc<Mutex<Vec<ActiveSound>>>,
    pub pending_queue: Arc<Mutex<Vec<QueueItem>>>,
    routing: Arc<Mutex<Routing>>,
    seek_errors_tx: Sender<String>,
    seek_errors_rx: Receiver<String>,
}

struct Routing {
    mode: crate::config::RoutingMode,
    direct_targets: Vec<String>,
}

pub const DEFAULT_DEVICE: &str = "Default";

impl AudioEngine {
    pub fn init(routing_mode: crate::config::RoutingMode, direct_targets: Vec<String>) -> Self {
        let (seek_errors_tx, seek_errors_rx) = mpsc::channel();
        Self {
            active_sounds: Arc::new(Mutex::new(Vec::new())),
            pending_queue: Arc::new(Mutex::new(Vec::new())),
            routing: Arc::new(Mutex::new(Routing { mode: routing_mode, direct_targets })),
            seek_errors_tx,
            seek_errors_rx,
        }
    }

    pub fn update_routing(&self, mode: crate::config::RoutingMode, direct_targets: Vec<String>) {
        use crate::config::RoutingMode::DirectTarget;

        let mut routing = self.routing.lock().unwrap();
        if routing.mode == DirectTarget {
            for target in &routing.direct_targets {
                if mode != DirectTarget || !direct_targets.contains(target) {
                    crate::pipewire_routing::unlink_target(target);
                }
            }
        }
        routing.mode = mode;
        routing.direct_targets = direct_targets;
    }

    pub fn has_active_sounds(&self) -> bool {
        self.active_sounds.lock().map(|a| !a.is_empty()).unwrap_or(false)
    }

    pub fn stop_all(&self) {
        self.clear_active_sounds();
        self.clear_queue();
    }

    pub fn stop_playing(&self, state: &crate::config::AppState) {
        self.clear_active_sounds();
        self.play_next_in_queue(state);
    }

    fn clear_active_sounds(&self) {
        if let Ok(mut active) = self.active_sounds.lock() {
            active.clear();
        }
    }

    pub fn clear_queue(&self) {
        if let Ok(mut queue) = self.pending_queue.lock() {
            queue.clear();
        }
    }

    pub fn update_live_volume(&self, sound_id: Uuid, local_vol: f32, mic_vol: f32) {
        if let Ok(active) = self.active_sounds.lock() {
            for s in active.iter().filter(|s| s.sound_id == sound_id) {
                for sink in &s.sinks {
                    let v = if sink.is_mic { mic_vol } else { local_vol };
                    sink.volume.store(v.to_bits(), Ordering::Relaxed);
                }
            }
        }
    }

    pub fn update_live_channels(&self, sound_id: Uuid, headphones_enabled: bool, mic_enabled: bool) {
        if let Ok(active) = self.active_sounds.lock() {
            for s in active.iter().filter(|s| s.sound_id == sound_id) {
                for sink in &s.sinks {
                    let enabled = if sink.is_mic {
                        mic_enabled
                    } else {
                        headphones_enabled
                    };
                    sink.is_enabled.store(enabled, Ordering::Relaxed);
                }
            }
        }
    }

    pub fn toggle_pause(&self, play_id: Uuid) {
        if let Ok(active) = self.active_sounds.lock() {
            if let Some(sound) = active.iter().find(|s| s.play_id == play_id) {
                for sink in &sound.sinks {
                    let current = sink.is_paused.load(Ordering::Relaxed);
                    sink.is_paused.store(!current, Ordering::Relaxed);
                }
            }
        }
    }

    pub fn toggle_loop(&self, play_id: Uuid) {
        if let Ok(active) = self.active_sounds.lock() {
            if let Some(sound) = active.iter().find(|s| s.play_id == play_id) {
                for sink in &sound.sinks {
                    let current = sink.is_looping.load(Ordering::Relaxed);
                    sink.is_looping.store(!current, Ordering::Relaxed);
                }
            }
        }
    }

    pub fn seek(&self, play_id: Uuid, seconds: f64) {
        if !seconds.is_finite() {
            return;
        }
        if let Ok(active) = self.active_sounds.lock() {
            let Some(sound) = active.iter().find(|sound| sound.play_id == play_id) else {
                return;
            };
            if sound.starting() {
                return;
            }
            let Some((_, format)) = sound.timeline_sink() else {
                return;
            };
            let Some(duration) = format.duration_secs else {
                return;
            };
            let rate = f64::from(format.sample_rate);
            let last_frame = ((duration * rate).round() as u64).saturating_sub(1);
            let frame = ((seconds.clamp(0.0, duration) * rate).round() as u64).min(last_frame);
            let mut seek = sound.playback.seek.lock().unwrap();
            if !seek.closed {
                let mut outputs = [false; 2];
                for sink in &sound.sinks {
                    outputs[usize::from(sink.is_mic)] = !sink.empty() && sink.format.get().is_some();
                }
                seek.queue(SeekRequest { frame, outputs });
            }
        }
    }

    pub fn take_seek_error(&self) -> Option<String> {
        self.seek_errors_rx.try_recv().ok()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn play_sound(
        &self,
        sound_id: Uuid,
        name: &str,
        path: &Path,
        volume_playback: f32,
        volume_out: f32,
        headphones: bool,
        mic: bool,
        default_headphone_device: &str,
        default_mic_sink: &str,
        allow_overlap: bool,
        queue_sounds: bool,
    ) {
        if !allow_overlap {
            let is_playing = !self.active_sounds.lock().unwrap().is_empty();
            if is_playing {
                if queue_sounds {
                    if let Ok(mut queue) = self.pending_queue.lock() {
                        queue.push(QueueItem {
                            queue_id: Uuid::new_v4(),
                            sound_id,
                            name: name.to_string(),
                            path: path.to_path_buf(),
                            headphones,
                            mic,
                            default_headphone_device: default_headphone_device.to_string(),
                            default_mic_sink: default_mic_sink.to_string(),
                        });
                    }
                    return;
                } else {
                    self.stop_all();
                }
            }
        }

        let playback = Arc::new(Playback {
            data: OnceLock::new(),
            extension: path.extension().and_then(|ext| ext.to_str()).map(str::to_owned),
            seek: Mutex::new(SeekState::default()),
            stop: Arc::new(AtomicBool::new(false)),
            starting: AtomicBool::new(true),
        });
        let sinks = [
            Arc::new(PulseSink::new(playback.stop.clone(), volume_playback, false, headphones)),
            Arc::new(PulseSink::new(playback.stop.clone(), volume_out, true, mic)),
        ];

        // Publish the controls before touching the file or the audio server.
        self.active_sounds.lock().unwrap().push(ActiveSound {
            play_id: Uuid::new_v4(),
            sound_id,
            name: name.to_string(),
            sinks: sinks.clone(),
            playback: playback.clone(),
        });
        let path = path.to_path_buf();
        let devices = [default_headphone_device.to_owned(), default_mic_sink.to_owned()];
        let routing = self.routing.clone();
        let seek_errors = self.seek_errors_tx.clone();

        std::thread::spawn(move || {
            let mode = routing.lock().unwrap().mode.clone();
            let loaded = if playback.stop.load(Ordering::Relaxed) {
                false
            } else {
                match std::fs::read(&path) {
                    Ok(data) => playback.data.set(data.into()).is_ok(),
                    Err(error) => {
                        eprintln!("[nisound] couldn't read {}: {error}", path.display());
                        false
                    }
                }
            };
            for (sink, device) in sinks.iter().zip(&devices) {
                let started = loaded
                    && !playback.stop.load(Ordering::Relaxed)
                    && Self::spawn_sink(&playback, sink, device, &mode, &routing, &seek_errors).is_some();
                if !started {
                    sink.finished_flag.store(true, Ordering::Relaxed);
                }
            }
            playback.starting.store(false, Ordering::Release);
        });
    }

    fn spawn_sink(
        playback: &Arc<Playback>,
        sink: &PulseSink,
        device_name: &str,
        mode: &crate::config::RoutingMode,
        routing: &Mutex<Routing>,
        seek_errors: &Sender<String>,
    ) -> Option<()> {
        let is_mic = sink.is_mic;
        let decoder = match playback.decoder() {
            Ok(d) => d,
            Err(e) => {
                eprintln!("[nisound] decode error: {e}");
                return None;
            }
        };

        let channels = decoder.channels;
        let sample_rate = decoder.sample_rate;
        let duration_secs = decoder.duration_secs();

        let spec = Spec {
            format: Format::S16NE,
            channels: channels as u8,
            rate: sample_rate,
        };
        if !spec.is_valid() {
            return None;
        }

        let system_default = device_name.is_empty() || device_name == DEFAULT_DEVICE;
        let direct = is_mic && *mode == crate::config::RoutingMode::DirectTarget;
        let target_sink = if direct || (is_mic && system_default) {
            Some(crate::pulse_devices::MIC_SINK_NAME)
        } else {
            (!system_default).then_some(device_name)
        };

        let stream_name = format!("nisound-{}", Uuid::new_v4());

        let simple = Simple::new(
            None,
            "Nisound",
            Direction::Playback,
            target_sink,
            &stream_name,
            &spec,
            None,
            None,
        )
        .ok()?;

        if playback.stop.load(Ordering::Relaxed) {
            return None;
        }

        if let Some(sink_name) = target_sink {
            let priming_ms = 50u32;
            let priming_frames = (sample_rate * priming_ms / 1000) as usize;
            let silence = vec![0u8; priming_frames * channels as usize * 2];
            let _ = simple.write(&silence);
            if playback.stop.load(Ordering::Relaxed) {
                return None;
            }

            if direct {
                let active_targets = crate::pipewire_routing::list_active_targets();
                // Serialize link creation with mode changes and unlinking.
                let routing = routing.lock().unwrap();
                if routing.mode == crate::config::RoutingMode::DirectTarget && !playback.stop.load(Ordering::Relaxed) {
                    let selected: Vec<_> = active_targets.into_iter()
                        .filter(|target| routing.direct_targets.contains(&target.display_name))
                        .collect();
                    crate::pipewire_routing::link_stream_to_targets(&selected);
                }
            } else {
                move_stream_to_sink(&stream_name, sink_name);
            }
        }

        let thread_stop = sink.stop_flag.clone();
        let thread_finished = sink.finished_flag.clone();
        let thread_enabled = sink.is_enabled.clone();
        let thread_volume = sink.volume.clone();
        let thread_paused = sink.is_paused.clone();
        let thread_looping = sink.is_looping.clone();
        let thread_progress = sink.progress_frames.clone();
        let _ = sink.format.set(PlaybackFormat { sample_rate, duration_secs });
        let playback = playback.clone();
        let seek_errors = seek_errors.clone();

        std::thread::spawn(move || {
            const CHUNK_FRAMES: usize = 2048;
            let chunk_samples = CHUNK_FRAMES * channels as usize;
            let output = usize::from(is_mic);
            let mut decoder = decoder;
            let mut byte_buf: Vec<u8> = Vec::with_capacity(chunk_samples * 2);
            let mut frames_played = 0;
            let mut at_end = false;
            let mut drain_deadline = None;

            'outer: while !thread_stop.load(Ordering::Relaxed) {
                let (position, request) = {
                    let mut seek = playback.seek.lock().unwrap();
                    let position = seek.ready[output].take();
                    let request = if !seek.preparing && seek.outputs_pending == 0 {
                        seek.request.take()
                    } else {
                        None
                    };
                    if request.is_some() {
                        seek.preparing = true;
                    }
                    (position, request)
                };
                if let Some(request) = request {
                    // Commit only once every output has a decoder at the new position.
                    let prepared = playback.prepare_seek(request);
                    let mut seek = playback.seek.lock().unwrap();
                    seek.preparing = false;
                    if !seek.closed && seek.request.is_none() {
                        match prepared {
                            Ok(ready) => {
                                seek.outputs_pending = ready.iter().flatten().count();
                                seek.ready = ready;
                            }
                            Err(error) => {
                                seek.target_frame = None;
                                let _ = seek_errors.send(format!("Couldn't seek in this sound ({error})."));
                            }
                        }
                    }
                    continue;
                }
                if let Some(position) = position {
                    if let Err(error) = simple.flush() {
                        thread_stop.store(true, Ordering::Relaxed);
                        *playback.seek.lock().unwrap() = SeekState { closed: true, ..SeekState::default() };
                        let _ = seek_errors.send(format!("Couldn't reset the audio output after seeking ({error})."));
                        break;
                    }
                    decoder = position.decoder;
                    frames_played = position.frame;
                    {
                        let mut seek = playback.seek.lock().unwrap();
                        thread_progress.store(frames_played, Ordering::Relaxed);
                        seek.applied();
                    }
                    at_end = false;
                    drain_deadline = None;
                }

                if thread_paused.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }

                if at_end {
                    if thread_looping.load(Ordering::Relaxed) {
                        if let Ok(new_decoder) = playback.decoder() {
                            decoder = new_decoder;
                            frames_played = 0;
                            thread_progress.store(0, Ordering::Relaxed);
                            at_end = false;
                            drain_deadline = None;
                            continue;
                        }
                    }
                    // Keep accepting seeks while PulseAudio plays the last queued samples.
                    let deadline = drain_deadline.get_or_insert_with(|| {
                        let latency = simple.get_latency().map_or(0, |latency| latency.0);
                        Instant::now() + Duration::from_micros(latency)
                    });
                    if Instant::now() < *deadline {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    let mut seek = playback.seek.lock().unwrap();
                    if seek.busy() {
                        drop(seek);
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    seek.closed = true;
                    break;
                }

                byte_buf.clear();
                let channel_on = thread_enabled.load(Ordering::Relaxed);
                let current_vol = if channel_on {
                    f32::from_bits(thread_volume.load(Ordering::Relaxed)).clamp(0.0, 2.0)
                } else {
                    0.0
                };
                
                for _ in 0..chunk_samples {
                    match decoder.next() {
                        Some(sample) => {
                            let scaled = (sample as f32 * current_vol)
                                .clamp(i16::MIN as f32, i16::MAX as f32)
                                as i16;
                            byte_buf.extend_from_slice(&scaled.to_ne_bytes());
                        }
                        None => {
                            at_end = true;
                            break;
                        }
                    }
                    if thread_stop.load(Ordering::Relaxed) {
                        break 'outer;
                    }
                }
                
                if byte_buf.is_empty() {
                    continue;
                }
                if simple.write(&byte_buf).is_err() {
                    // This output can no longer take part in a pending seek.
                    let mut seek = playback.seek.lock().unwrap();
                    if seek.busy() {
                        thread_stop.store(true, Ordering::Relaxed);
                        let _ = seek_errors.send("An audio output disconnected while seeking.".to_owned());
                    }
                    *seek = SeekState { closed: true, ..SeekState::default() };
                    break;
                }
                frames_played += (byte_buf.len() / (channels as usize * 2)) as u64;
                thread_progress.store(frames_played, Ordering::Relaxed);
            }

            if thread_stop.load(Ordering::Relaxed) {
                let _ = simple.flush();
            } else {
                let _ = simple.drain();
            }

            thread_finished.store(true, Ordering::Relaxed);
        });

        Some(())
    }

    pub fn stop_sound(&self, play_id: Uuid, state: &crate::config::AppState) {
        let mut trigger_queue = false;
        if let Ok(mut active) = self.active_sounds.lock() {
            if let Some(pos) = active.iter().position(|s| s.play_id == play_id) {
                active.remove(pos);
            }
            if active.is_empty() {
                trigger_queue = true;
            }
        }

        if trigger_queue {
            self.play_next_in_queue(state);
        }
    }

    pub fn play_next_in_queue(&self, state: &crate::config::AppState) {
        let next_item = {
            if let Ok(mut queue) = self.pending_queue.lock() {
                if !queue.is_empty() {
                    Some(queue.remove(0))
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some(item) = next_item {
            let (v_local, v_mic) = if let Some(s) = state.sounds.get(&item.sound_id) {
                if s.use_global_volume {
                    (state.settings.global_volume_playback, state.settings.global_volume_out)
                } else {
                    (s.volume_playback, s.volume_out)
                }
            } else {
                (1.0, 1.0)
            };

            self.play_sound(
                item.sound_id,
                &item.name,
                &item.path,
                v_local,
                v_mic,
                item.headphones,
                item.mic,
                &item.default_headphone_device,
                &item.default_mic_sink,
                false,
                true,
            );
        }
    }

    pub fn clean_dead_sinks(&self, state: &crate::config::AppState) {
        let mut trigger_queue = false;

        if let Ok(mut active) = self.active_sounds.lock() {
            if !active.is_empty() {
                let was_playing = true;
                active.retain(|s| s.sinks.iter().any(|sink| !sink.empty()));
                if was_playing && active.is_empty() {
                    trigger_queue = true;
                }
            }
        }

        if trigger_queue {
            self.play_next_in_queue(state);
        }
    }
}

fn move_stream_to_sink(stream_name: &str, sink_name: &str) {
    let mut proplist = match Proplist::new() {
        Some(p) => p,
        None => return,
    };
    let _ = proplist.set_str(pulse::proplist::properties::APPLICATION_NAME, "Nisound");

    let mut mainloop = match Mainloop::new() {
        Some(m) => m,
        None => return,
    };

    let context = match Context::new_with_proplist(&mainloop, "NisoundMoveStream", &proplist) {
        Some(c) => std::cell::RefCell::new(c),
        None => return,
    };

    if context
        .borrow_mut()
        .connect(None, ContextFlagSet::NOFLAGS, None)
        .is_err()
    {
        return;
    }

    loop {
        match mainloop.iterate(true) {
            IterateResult::Quit(_) | IterateResult::Err(_) => return,
            IterateResult::Success(_) => {}
        }
        match context.borrow().get_state() {
            pulse::context::State::Ready => break,
            pulse::context::State::Failed | pulse::context::State::Terminated => return,
            _ => {}
        }
    }

    let found_index: std::rc::Rc<std::cell::RefCell<Option<u32>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));
    let done: std::rc::Rc<std::cell::RefCell<bool>> = std::rc::Rc::new(std::cell::RefCell::new(false));

    let found_for_cb = found_index.clone();
    let done_for_cb = done.clone();
    let target_name = stream_name.to_string();
    let op = context
        .borrow()
        .introspect()
        .get_sink_input_info_list(move |res| {
            if let pulse::callbacks::ListResult::Item(info) = res {
                let name = info.name.as_ref().map(|c| c.to_string()).unwrap_or_default();
                if name == target_name {
                    *found_for_cb.borrow_mut() = Some(info.index);
                }
            } else if matches!(res, pulse::callbacks::ListResult::End) {
                *done_for_cb.borrow_mut() = true;
            }
        });
    while !*done.borrow() {
        mainloop.iterate(true);
    }
    drop(op);

    let index = match *found_index.borrow() {
        Some(i) => i,
        None => {
            context.borrow_mut().disconnect();
            return;
        }
    };

    let move_done: std::rc::Rc<std::cell::RefCell<bool>> =
        std::rc::Rc::new(std::cell::RefCell::new(false));
    let move_done_cb = move_done.clone();
    let op = {
        let mut introspector = context.borrow().introspect();
        introspector.move_sink_input_by_name(
            index,
            sink_name,
            Some(Box::new(move |_success| {
                *move_done_cb.borrow_mut() = true;
            })),
        )
    };
    while !*move_done.borrow() {
        mainloop.iterate(true);
    }
    drop(op);

    context.borrow_mut().disconnect();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_holds_latest_seek_until_both_outputs_publish_progress() {
        let audio = AudioEngine::init(crate::config::RoutingMode::VirtualMic, Vec::new());
        let play_id = Uuid::new_v4();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let playback = Arc::new(Playback {
            data: OnceLock::new(),
            extension: None,
            seek: Mutex::new(SeekState::default()),
            stop: stop_flag.clone(),
            starting: AtomicBool::new(false),
        });
        let sinks = [false, true].map(|is_mic| {
            let sink = PulseSink::new(stop_flag.clone(), 1.0, is_mic, true);
            sink.progress_frames.store(24_000, Ordering::Relaxed);
            assert!(sink.format.set(PlaybackFormat {
                sample_rate: 24_000,
                duration_secs: Some(10.0),
            }).is_ok());
            Arc::new(sink)
        });
        let sound = ActiveSound {
            play_id,
            sound_id: Uuid::new_v4(),
            name: "Seek test".to_owned(),
            sinks,
            playback: playback.clone(),
        };
        let progress = sound.sinks[0].progress_frames.clone();
        audio.active_sounds.lock().unwrap().push(sound);
        let position = || audio.active_sounds.lock().unwrap()[0].timeline_position().0;

        assert_eq!(position(), 1.0);
        audio.seek(play_id, 5.0);
        assert_eq!(position(), 5.0);
        {
            let mut seek = playback.seek.lock().unwrap();
            seek.request.take().unwrap();
            seek.outputs_pending = 2;
            seek.applied();
        }
        assert_eq!(position(), 5.0);

        audio.seek(play_id, 7.0);
        progress.store(120_000, Ordering::Relaxed);
        playback.seek.lock().unwrap().applied();
        assert_eq!(position(), 7.0);
        {
            let mut seek = playback.seek.lock().unwrap();
            seek.request.take().unwrap();
            seek.outputs_pending = 2;
            seek.applied();
            progress.store(168_000, Ordering::Relaxed);
            seek.applied();
        }
        assert_eq!(position(), 7.0);
        progress.store(192_000, Ordering::Relaxed);
        assert_eq!(position(), 8.0);
    }
}
