mod lyrics;
mod decoder;
mod equalizer;
use equalizer::{Equalized, GainsControl};
use lyrics::{clean_filename_title, fetch_lyrics_online, has_synced_timestamps, load_lyrics, non_empty_lyrics};

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::mpsc::{channel, sync_channel, Sender, SyncSender};
use std::thread;
use std::time::{Duration, Instant};
use rodio::{OutputStream, Sink, Source};
use lofty::prelude::*;
use lofty::probe::Probe;
use crate::models::{AudioMetadata, LyricsState, PlaybackStatus, RepeatMode};
use crate::radio::{RadioSong, RadioStation};

pub enum AudioCommand {
    Play(PathBuf),
    PlayStream(RadioStation),
    StreamReady(u64, Result<Box<dyn Source<Item = f32> + Send>, String>),
    Pause,
    Resume,
    Stop,
    Shutdown,
    SetVolume(u32),
    SetEqualizer(crate::equalizer::Gains),
    Seek(Duration),
}

#[derive(Clone)]
pub struct VisualizerFrame {
    pub samples: [f32; 512],
    pub left_peak: f32,
    pub right_peak: f32,
}

#[derive(Clone)]
pub struct RadioState {
    pub station: RadioStation,
    pub connecting: bool,
    // Most recent first, from the station's song feed.
    pub songs: Vec<RadioSong>,
    // Identifies one tune-in, so stale song-feed pollers can exit.
    pub session: u64,
}

#[derive(Clone)]
pub struct AudioSharedState {
    pub current_track: Option<PathBuf>,
    // Set while a radio station is tuned in; current_track is None then.
    pub radio: Option<RadioState>,
    pub status: PlaybackStatus,
    pub elapsed_secs: u64,
    pub elapsed_millis: u64,
    pub duration_secs: u64,
    pub volume: u32,
    pub repeat: RepeatMode,
    pub shuffle: bool,
    pub metadata: Option<AudioMetadata>,
    pub lyrics_state: LyricsState,
    // Bumped on every track start so a stale lyrics lookup for a replayed track stops.
    pub lyrics_generation: u64,
    pub device_error: Option<String>,
    pub visualizer_data: Vec<f32>,
    pub visualizer_peaks: Vec<f32>,
    pub visualizer_decay: f32,
    pub left_level: f32,
    pub right_level: f32,
}

pub struct AudioEngine {
    pub command_tx: Sender<AudioCommand>,
    pub shared_state: Arc<Mutex<AudioSharedState>>,
}

impl AudioEngine {
    pub fn new(event_tx: Sender<crate::events::Event>, default_volume: u32, default_repeat: RepeatMode, default_shuffle: bool, default_decay: f32) -> Self {
        let (command_tx, command_rx) = channel::<AudioCommand>();
        let shared_state = Arc::new(Mutex::new(AudioSharedState {
            current_track: None,
            radio: None,
            status: PlaybackStatus::Stopped,
            elapsed_secs: 0,
            elapsed_millis: 0,
            duration_secs: 0,
            volume: default_volume,
            repeat: default_repeat,
            shuffle: default_shuffle,
            metadata: None,
            lyrics_state: LyricsState::NotFound,
            lyrics_generation: 0,
            device_error: None,
            visualizer_data: vec![0.0; 160],
            visualizer_peaks: vec![0.0; 160],
            visualizer_decay: default_decay,
            left_level: 0.0,
            right_level: 0.0,
        }));

        #[cfg(target_os = "linux")]
        if crate::shared_player_client() {
            crate::ipc::remote_audio(command_rx, Arc::clone(&shared_state));
            return Self { command_tx, shared_state };
        }

        let state_clone = Arc::clone(&shared_state);
        let equalizer = Arc::new(GainsControl::default());
        let stream_tx = command_tx.clone();
        thread::spawn(move || {
            // Si falla el dispositivo de audio, guardamos el error en el estado
            // pa que la UI lo pueda mostrar en lugar de tronar silencioso
            let stream_result = OutputStream::try_default();
            let mut _stream = None;
            let mut stream_handle = None;

            match stream_result {
                Ok((s, h)) => {
                    _stream = Some(s);
                    stream_handle = Some(h);
                }
                Err(e) => {
                    let mut st = state_clone.lock().unwrap();
                    st.device_error = Some(e.to_string());
                }
            }

            let mut sink: Option<Sink> = None;
            if let Some(ref handle) = stream_handle
                && let Ok(s) = Sink::try_new(handle) {
                    sink = Some(s);
                }

            let mut last_tick = Instant::now();
            let mut elapsed_millis: u128 = 0;
            let (visualizer_tx, visualizer_rx) = sync_channel::<VisualizerFrame>(2);
            let hann: [f32; 512] = std::array::from_fn(|i|
                0.5 * (1.0 - (2.0 * std::f32::consts::PI * i as f32 / 511.0).cos()));
            let band_ranges: [(usize, usize); 160] = std::array::from_fn(|i| (
                (256.0 * (i as f32 / 160.0).powf(1.8)) as usize,
                (256.0 * ((i + 1) as f32 / 160.0).powf(1.8)) as usize));
            // Bumped on every play/stop so late stream connections are discarded.
            let mut stream_generation: u64 = 0;

            let mut pending_command = None;
            loop {
                loop {
                    let cmd = if let Some(command) = pending_command.take() { command } else { match command_rx.try_recv() {
                        Ok(cmd) => cmd,
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                    } };
                    match cmd {
                        AudioCommand::Shutdown => {
                            let mut state = state_clone.lock().unwrap();
                            state.status = PlaybackStatus::Stopped;
                            state.radio = None;
                            state.lyrics_generation = state.lyrics_generation.wrapping_add(1);
                            return;
                        }
                        AudioCommand::Play(path) => {
                            if let Some(ref s) = sink {
                                s.stop();
                            }
                            stream_generation += 1;
                            state_clone.lock().unwrap().radio = None;
                            elapsed_millis = 0;
                            while visualizer_rx.try_recv().is_ok() {}

                            let prepared = (|| -> Result<_, String> {
                                let handle = stream_handle.as_ref()
                                    .ok_or_else(|| "No audio output device is available".to_string())?;
                                let new_sink = Sink::try_new(handle).map_err(|e| e.to_string())?;
                                let source = decoder::open(&path)?;
                                Ok((new_sink, source))
                            })();
                            let source = match prepared {
                                Ok((new_sink, source)) => {
                                    sink = Some(new_sink);
                                    source
                                }
                                Err(error) => {
                                    let mut st = state_clone.lock().unwrap();
                                    st.current_track = None;
                                    st.status = PlaybackStatus::Stopped;
                                    st.elapsed_secs = 0;
                                    st.elapsed_millis = 0;
                                    st.duration_secs = 0;
                                    st.metadata = None;
                                    st.lyrics_state = LyricsState::NotFound;
                                    st.device_error = Some(format!("Cannot play {}: {error}", path.display()));
                                    st.visualizer_data.fill(0.0);
                                    st.visualizer_peaks.fill(0.0);
                                    st.left_level = 0.0;
                                    st.right_level = 0.0;
                                    continue;
                                }
                            };
                            let decoder_duration = source.total_duration()
                                .map(|d| d.as_secs())
                                .filter(|&s| s > 0);

                            let current_vol = {
                                let st = state_clone.lock().unwrap();
                                st.volume
                            };

                            // Arrancamos la reproducción de volada, sin esperar
                            // tags ni letras — eso lo jalamos en otro hilo
                            if let Some(ref s) = sink {
                                s.set_volume(current_vol as f32 / 100.0);
                                let source = Equalized::new(source.convert_samples::<f32>(), Arc::clone(&equalizer));
                                let vis_source = VisualizerSource::new(source, visualizer_tx.clone());
                                s.append(vis_source);
                            }

                            {
                                let mut st = state_clone.lock().unwrap();
                                st.device_error = None;
                                st.current_track = Some(path.clone());
                                st.status = PlaybackStatus::Playing;
                                st.elapsed_secs = 0;
                                st.elapsed_millis = 0;
                                st.duration_secs = decoder_duration.unwrap_or(0);
                                st.metadata = None;
                                st.lyrics_state = LyricsState::Loading;
                                st.lyrics_generation = st.lyrics_generation.wrapping_add(1);
                            }
                            last_tick = Instant::now();

                            // Hilo aparte pa leer los tags y buscar letras
                            // sin bloquear el loop principal de audio
                            let bg_state = Arc::clone(&state_clone);
                            let bg_path = path.clone();
                            let bg_generation = state_clone.lock().unwrap().lyrics_generation;
                            thread::spawn(move || {
                                let mut title = None;
                                let mut artist = None;
                                let mut album = None;
                                let mut duration_secs: Option<u64> = None;
                                let mut track = None;
                                let mut genre = None;
                                let mut year = None;
                                let mut bitrate = None;
                                let mut sample_rate = None;
                                let mut codec = None;
                                let mut lyrics = load_lyrics(&bg_path);

                                if let Ok(tagged_file) = Probe::open(&bg_path).and_then(|p| p.read()) {
                                    if let Some(tag) = tagged_file.primary_tag().or(tagged_file.first_tag()) {
                                        title = tag.title().filter(|s| !s.trim().is_empty()).map(|s| s.to_string());
                                        artist = tag.artist().filter(|s| !s.trim().is_empty()).map(|s| s.to_string());
                                        album = tag.album().map(|s| s.to_string());
                                        genre = tag.genre().map(|s| s.to_string());
                                        track = tag.track();
                                        year = tag.year();

                                        // Si no encontramos letra en disco, checamos si viene
                                        // embebida en el tag del archivo
                                        if lyrics.is_none() {
                                            lyrics = tagged_file.tags().iter().find_map(|tag| {
                                                tag.get_string(&lofty::tag::ItemKey::Lyrics)
                                                    .and_then(non_empty_lyrics)
                                            });
                                        }
                                    }
                                    let properties = tagged_file.properties();
                                    let lofty_dur = properties.duration().as_secs();
                                    if lofty_dur > 0 {
                                        duration_secs = Some(lofty_dur);
                                    }
                                    bitrate = properties.audio_bitrate();
                                    sample_rate = properties.sample_rate();
                                    codec = Some(format!("{:?}", tagged_file.file_type()));
                                }

                                // Si no hay título en el tag, usamos el nombre del archivo
                                let resolved_title = title.clone().or_else(|| {
                                    bg_path
                                        .file_stem()
                                        .map(|f| clean_filename_title(&f.to_string_lossy()))
                                        .filter(|title| !title.is_empty())
                                });

                                // Ojo: verificamos que la rola siga siendo la misma
                                // antes de escribir, no vaya a ser que ya cambiaron de track
                                {
                                    let mut st = bg_state.lock().unwrap();
                                    if st.current_track.as_deref() == Some(&bg_path) {
                                        if let Some(d) = duration_secs {
                                            st.duration_secs = d;
                                        }
                                        st.metadata = Some(AudioMetadata {
                                            title: resolved_title.clone(),
                                            artist: artist.clone(),
                                            album: album.clone(),
                                            duration_secs,
                                            track,
                                            genre,
                                            year,
                                            bitrate,
                                            sample_rate,
                                            codec,
                                            lyrics: lyrics.clone(),
                                        });
                                        st.lyrics_state = if lyrics.is_some() {
                                            LyricsState::Found(lyrics.clone().unwrap())
                                        } else {
                                            LyricsState::Fetching
                                        };
                                    }
                                }

                                // Sin letra local, o letra local sin tiempos: buscamos en línea.
                                // Plain local lyrics stay on screen while we look for a synced copy.
                                let synced_only = lyrics.is_some();
                                if lyrics.as_deref().is_none_or(|text| !has_synced_timestamps(text)) {
                                    let is_current = || {
                                        let st = bg_state.lock().unwrap();
                                        st.lyrics_generation == bg_generation && st.current_track.as_deref() == Some(&bg_path)
                                    };
                                    if let Some(ref t) = resolved_title {
                                        fetch_lyrics_with_retries(
                                            &bg_state,
                                            &is_current,
                                            t,
                                            artist.as_deref(),
                                            album.as_deref(),
                                            duration_secs.or(decoder_duration),
                                            synced_only,
                                        );
                                    } else if !synced_only {
                                        let mut st = bg_state.lock().unwrap();
                                        if st.current_track.as_deref() == Some(&bg_path) {
                                            st.lyrics_state = LyricsState::NotFound;
                                        }
                                    }
                                }
                            });
                        }
                        AudioCommand::PlayStream(station) => {
                            if let Some(ref s) = sink {
                                s.stop();
                            }
                            stream_generation += 1;
                            elapsed_millis = 0;
                            while visualizer_rx.try_recv().is_ok() {}
                            {
                                let mut st = state_clone.lock().unwrap();
                                let same_station = st.radio.as_ref().is_some_and(|r| r.station == station);
                                let songs = st.radio.take().filter(|_| same_station).map(|r| r.songs).unwrap_or_default();
                                st.current_track = None;
                                st.radio = Some(RadioState { station: station.clone(), connecting: true, songs, session: stream_generation });
                                st.status = PlaybackStatus::Stopped;
                                st.elapsed_secs = 0;
                                st.elapsed_millis = 0;
                                st.duration_secs = 0;
                                st.metadata = Some(station_metadata(&station, None));
                                st.lyrics_state = LyricsState::NotFound;
                                st.device_error = None;
                                st.visualizer_data.fill(0.0);
                                st.visualizer_peaks.fill(0.0);
                                st.left_level = 0.0;
                                st.right_level = 0.0;
                            }
                            // Connecting can take seconds; keep the audio loop responsive.
                            let generation = stream_generation;
                            let tx = stream_tx.clone();
                            let url = station.stream_url();
                            thread::spawn(move || {
                                let _ = tx.send(AudioCommand::StreamReady(generation, decoder::open_stream(&url)));
                            });
                            spawn_song_feed(Arc::clone(&state_clone), station, stream_generation);
                        }
                        AudioCommand::StreamReady(generation, result) => {
                            if generation != stream_generation {
                                continue;
                            }
                            let prepared = result.and_then(|source| {
                                let handle = stream_handle.as_ref()
                                    .ok_or_else(|| "No audio output device is available".to_string())?;
                                let new_sink = Sink::try_new(handle).map_err(|e| e.to_string())?;
                                Ok((new_sink, source))
                            });
                            let mut st = state_clone.lock().unwrap();
                            match prepared {
                                Ok((new_sink, source)) => {
                                    new_sink.set_volume(st.volume as f32 / 100.0);
                                    let source = Equalized::new(source, Arc::clone(&equalizer));
                                    new_sink.append(VisualizerSource::new(source, visualizer_tx.clone()));
                                    sink = Some(new_sink);
                                    if let Some(ref mut radio) = st.radio {
                                        radio.connecting = false;
                                    }
                                    st.status = PlaybackStatus::Playing;
                                    elapsed_millis = 0;
                                    last_tick = Instant::now();
                                }
                                Err(error) => {
                                    let name = st.radio.take().map(|r| r.station.name).unwrap_or("station");
                                    st.status = PlaybackStatus::Stopped;
                                    st.metadata = None;
                                    st.device_error = Some(format!("Cannot tune in to {name}: {error}"));
                                }
                            }
                        }
                        AudioCommand::Pause => {
                            let mut st = state_clone.lock().unwrap();
                            if st.radio.is_some() {
                                // Live radio can't be buffered indefinitely; drop the
                                // connection and tune in again on resume.
                                stream_generation += 1;
                                if let Some(ref s) = sink {
                                    s.stop();
                                }
                                if let Some(ref mut radio) = st.radio {
                                    radio.connecting = false;
                                }
                            } else if let Some(ref s) = sink {
                                s.pause();
                            }
                            st.status = PlaybackStatus::Paused;
                        }
                        AudioCommand::Resume => {
                            let station = state_clone.lock().unwrap().radio.as_ref().map(|r| r.station.clone());
                            if let Some(station) = station {
                                let _ = stream_tx.send(AudioCommand::PlayStream(station));
                                continue;
                            }
                            if let Some(ref s) = sink {
                                s.play();
                            }
                            let mut st = state_clone.lock().unwrap();
                            st.status = PlaybackStatus::Playing;
                            last_tick = Instant::now();
                        }
                        AudioCommand::Stop => {
                            if let Some(ref s) = sink {
                                s.stop();
                            }
                            stream_generation += 1;
                            let mut st = state_clone.lock().unwrap();
                            st.radio = None;
                            st.current_track = None;
                            st.status = PlaybackStatus::Stopped;
                            st.elapsed_secs = 0;
                            st.elapsed_millis = 0;
                            st.duration_secs = 0;
                            st.metadata = None;
                            st.lyrics_state = LyricsState::NotFound;
                            st.visualizer_data.fill(0.0);
                            st.visualizer_peaks.fill(0.0);
                            elapsed_millis = 0;
                        }
                        AudioCommand::SetEqualizer(gains) => equalizer.set(gains),
                        AudioCommand::SetVolume(vol) => {
                            let mut st = state_clone.lock().unwrap();
                            st.volume = vol.min(100);
                            if let Some(ref s) = sink {
                                s.set_volume(st.volume as f32 / 100.0);
                            }
                        }
                        AudioCommand::Seek(pos) => {
                            if let Some(ref s) = sink
                                && s.try_seek(pos).is_ok() {
                                    elapsed_millis = pos.as_millis();
                                    let mut st = state_clone.lock().unwrap();
                                    st.elapsed_secs = pos.as_secs();
                                    st.elapsed_millis = pos.as_millis().min(u64::MAX as u128) as u64;
                                    last_tick = Instant::now();
                                }
                        }
                    }
                }

                // Compute delta before decay so it can be used for time-normalized decay
                let now = Instant::now();
                let delta = now.duration_since(last_tick);
                last_tick = now;
                // How many 60fps frames elapsed — used to normalize decay to frame rate
                let dt_frames = (delta.as_secs_f32() * 60.0).clamp(0.5, 4.0);

                // Jalamos todos los frames del visualizador que hayan llegado en este tick
                let mut latest_frame = None;
                let mut last_left_peak = 0.0f32;
                let mut last_right_peak = 0.0f32;
                while let Ok(frame) = visualizer_rx.try_recv() {
                    last_left_peak = last_left_peak.max(frame.left_peak);
                    last_right_peak = last_right_peak.max(frame.right_peak);
                    latest_frame = Some(frame);
                }

                if let Some(frame) = latest_frame {
                    // Ventana de Hanning pa reducir el spectral leakage antes del FFT
                    let mut fft_input = [Complex::new(0.0, 0.0); 512];
                    for i in 0..512 {
                        fft_input[i] = Complex::new(frame.samples[i] * hann[i], 0.0);
                    }
                    fft(&mut fft_input);

                    let mut magnitudes = [0.0; 256];
                    for i in 0..256 {
                        let c = fft_input[i];
                        magnitudes[i] = (c.re * c.re + c.im * c.im).sqrt();
                    }

                    // Agrupamos en 160 bandas con escala logarítmica (exp 1.8)
                    // pa que los graves no se coman todo el espacio visual
                    let num_bars: usize = 160;
                    let mut new_bars = [0.0; 160];
                    for (i, bar) in new_bars.iter_mut().enumerate() {
                        let (start, end) = band_ranges[i];
                        let end = end.min(256).max(start + 1);

                        let sum: f32 = magnitudes[start..end].iter().sum();
                        let avg = sum / (end - start) as f32;

                        let boost = 1.0 + (i as f32 / num_bars as f32) * 2.5;
                        let raw_lin = avg * boost;
                        // Log-scale normalization so typical music fills 40-85% height
                        // log10 range [-1, 2.5] mapped to [0, 1]
                        let log_val = raw_lin.max(1e-10_f32).log10();
                        *bar = ((log_val + 1.0) / 3.5).clamp(0.0, 1.0);
                    }

                    // Aplicamos el filtro de decay: cada barra baja gradualmente
                    // en lugar de caerse de golpe cuando no hay señal
                    // Spatial smoothing (like cava's "monstercat" filter): blend each band
                    // with its neighbours so the spectrum forms one flowing shape instead of
                    // isolated spikes.
                    for _ in 0..2 {
                        let src = new_bars;
                        for i in 0..num_bars {
                            let l = src[i.saturating_sub(1)];
                            let r = src[(i + 1).min(num_bars - 1)];
                            new_bars[i] = 0.25 * l + 0.5 * src[i] + 0.25 * r;
                        }
                    }

                    let mut st = state_clone.lock().unwrap();
                    if st.visualizer_data.len() != num_bars {
                        st.visualizer_data = vec![0.0; num_bars];
                        st.visualizer_peaks = vec![0.0; num_bars];
                    }
                    // Time-normalized decay: config value is "per 60fps frame"; scale by
                    // actual elapsed frames so behavior is independent of thread wake rate.
                    let frame_decay = st.visualizer_decay.powf(dt_frames);
                    let peak_decay = 0.94_f32.powf(dt_frames);
                    // Rises ease in over a couple of frames instead of jumping instantly,
                    // which removes most of the flicker; falls still follow the decay setting.
                    let attack = 1.0 - 0.35_f32.powf(dt_frames);
                    let AudioSharedState { ref mut visualizer_data, ref mut visualizer_peaks, ref mut left_level, ref mut right_level, .. } = *st;
                    for ((vd, pk), &nb) in visualizer_data.iter_mut()
                        .zip(visualizer_peaks.iter_mut())
                        .zip(new_bars.iter())
                    {
                        *vd = if nb > *vd {
                            *vd + (nb - *vd) * attack
                        } else {
                            (*vd * frame_decay).max(nb)
                        };
                        if nb > *pk {
                            *pk = nb;
                        } else {
                            *pk = (*pk * peak_decay).max(0.0);
                        }
                    }
                    *left_level = (*left_level * frame_decay).max(last_left_peak);
                    *right_level = (*right_level * frame_decay).max(last_right_peak);
                } else {
                    let mut st = state_clone.lock().unwrap();
                    if st.status != PlaybackStatus::Playing {
                        st.visualizer_data.fill(0.0);
                        st.visualizer_peaks.fill(0.0);
                        st.left_level = 0.0;
                        st.right_level = 0.0;
                    } else {
                        let frame_decay = st.visualizer_decay.powf(dt_frames);
                        let peak_decay = 0.94_f32.powf(dt_frames);
                        let AudioSharedState { ref mut visualizer_data, ref mut visualizer_peaks, ref mut left_level, ref mut right_level, .. } = *st;
                        for (val, pk) in visualizer_data.iter_mut()
                            .zip(visualizer_peaks.iter_mut())
                        {
                            *val = (*val * frame_decay).max(0.0);
                            *pk = (*pk * peak_decay).max(0.0);
                        }
                        *left_level = (*left_level * frame_decay).max(0.0);
                        *right_level = (*right_level * frame_decay).max(0.0);
                    }
                }

                // Sacamos el send_finished del bloque del mutex pa no mandarlo
                // con el lock tomado — el send puede bloquearse un momento
                let send_finished = {
                    let mut st = state_clone.lock().unwrap();
                    if st.status == PlaybackStatus::Playing {
                        elapsed_millis += delta.as_millis();
                        st.elapsed_secs = (elapsed_millis / 1000) as u64;
                        st.elapsed_millis = elapsed_millis.min(u64::MAX as u128) as u64;

                        let mut empty = true;
                        if let Some(ref s) = sink {
                            empty = s.empty();
                        }

                        if empty && st.radio.is_some() {
                            // A live stream only ends when the connection drops;
                            // never advance the queue for it.
                            st.status = PlaybackStatus::Stopped;
                            st.device_error = Some("Radio stream disconnected — press Enter to tune in again".to_string());
                            st.visualizer_data.fill(0.0);
                            st.visualizer_peaks.fill(0.0);
                            elapsed_millis = 0;
                            false
                        } else if empty {
                            st.status = PlaybackStatus::Stopped;
                            st.elapsed_secs = 0;
                            st.elapsed_millis = 0;
                            st.current_track = None;
                            st.metadata = None;
                            st.visualizer_data.fill(0.0);
                            st.visualizer_peaks.fill(0.0);
                            elapsed_millis = 0;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };

                if send_finished {
                    let _ = event_tx.send(crate::events::Event::AudioFinished);
                }

                // Sleep on the command channel while idle; play/pause/seek wake
                // immediately, and active playback still updates at ~60 Hz.
                let playing = state_clone.lock().unwrap().status == PlaybackStatus::Playing;
                let timeout = Duration::from_millis(if playing { 16 } else { 250 });
                match command_rx.recv_timeout(timeout) {
                    Ok(command) => pending_command = Some(command),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {},
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        });

        Self {
            command_tx,
            shared_state,
        }
    }

    pub fn play(&self, path: PathBuf) {
        let _ = self.command_tx.send(AudioCommand::Play(path));
    }

    pub fn play_stream(&self, station: RadioStation) {
        let _ = self.command_tx.send(AudioCommand::PlayStream(station));
    }

    pub fn pause(&self) {
        let _ = self.command_tx.send(AudioCommand::Pause);
    }

    pub fn resume(&self) {
        let _ = self.command_tx.send(AudioCommand::Resume);
    }

    pub fn stop(&self) {
        let _ = self.command_tx.send(AudioCommand::Stop);
    }

    pub fn set_equalizer(&self, gains: crate::equalizer::Gains) {
        let _ = self.command_tx.send(AudioCommand::SetEqualizer(gains));
    }

    pub fn set_volume(&self, volume: u32) {
        let _ = self.command_tx.send(AudioCommand::SetVolume(volume));
    }

    pub fn seek(&self, position: Duration) {
        let _ = self.command_tx.send(AudioCommand::Seek(position));
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        // The stream worker owns a sender for connection callbacks, so channel
        // disconnection alone cannot release it when an App is dropped.
        let _ = self.command_tx.send(AudioCommand::Shutdown);
    }
}

fn station_metadata(station: &RadioStation, song: Option<&RadioSong>) -> AudioMetadata {
    AudioMetadata {
        title: Some(song.map_or(station.name, |s| s.title.as_str()).to_string()),
        artist: Some(song.map_or("SomaFM", |s| s.artist.as_str()).to_string()),
        album: Some(station.name.to_string()),
        duration_secs: None,
        track: None,
        genre: Some(station.genre.to_string()),
        year: None,
        bitrate: Some(128),
        sample_rate: None,
        codec: Some("MP3 stream".to_string()),
        lyrics: None,
    }
}

// Polls the station's song feed while it stays tuned in, so the player, MPRIS
// and Discord show the song on air instead of only the station name.
fn spawn_song_feed(state: Arc<Mutex<AudioSharedState>>, station: RadioStation, session: u64) {
    let tuned = move |state: &Arc<Mutex<AudioSharedState>>| {
        state.lock().unwrap().radio.as_ref().is_some_and(|r| r.session == session)
    };
    thread::spawn(move || {
        while tuned(&state) {
            if let Ok(songs) = crate::radio::fetch_songs(&station) {
                let mut st = state.lock().unwrap();
                let Some(ref mut radio) = st.radio else { return };
                if radio.session != session {
                    return;
                }
                radio.songs = songs;
                let metadata = station_metadata(&station, radio.songs.first());
                st.metadata = Some(metadata);
            }
            // Wake often enough to exit promptly after switching stations.
            for _ in 0..30 {
                thread::sleep(Duration::from_secs(1));
                if !tuned(&state) {
                    return;
                }
            }
        }
    });
}

// Wrapper sobre un Source de rodio que intercepta cada sample pa mandarlo
// al canal del visualizador sin interrumpir la reproducción normal
pub struct VisualizerSource<I>
where
    I: Source<Item = f32>,
{
    input: I,
    sender: SyncSender<VisualizerFrame>,
    frame: VisualizerFrame,
    frame_index: usize,
    channel_index: u16,
    sample_sum: f32,
    channels: u16,
}

impl<I> VisualizerSource<I>
where
    I: Source<Item = f32>,
{
    pub fn new(input: I, sender: SyncSender<VisualizerFrame>) -> Self {
        let channels = input.channels().max(1);
        Self {
            input,
            sender,
            frame: VisualizerFrame { samples: [0.0; 512], left_peak: 0.0, right_peak: 0.0 },
            frame_index: 0,
            channel_index: 0,
            sample_sum: 0.0,
            channels,
        }
    }
}

impl<I> Iterator for VisualizerSource<I>
where
    I: Source<Item = f32>,
{
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        let item = self.input.next();
        if let Some(sample) = item {
            self.sample_sum += sample;
            if self.channel_index == 0 {
                self.frame.left_peak = self.frame.left_peak.max(sample.abs());
            }
            if self.channel_index == 1 || self.channels == 1 {
                self.frame.right_peak = self.frame.right_peak.max(sample.abs());
            }
            self.channel_index += 1;
            if self.channel_index == self.channels {
                self.frame.samples[self.frame_index] = self.sample_sum / self.channels as f32;
                self.sample_sum = 0.0;
                self.channel_index = 0;
                self.frame_index += 1;
                if self.frame_index == 512 {
                    // Never wait on visualization from the device callback; drop frames if busy.
                    let _ = self.sender.try_send(self.frame.clone());
                    self.frame_index = 0;
                    self.frame.left_peak = 0.0;
                    self.frame.right_peak = 0.0;
                }
            }
        }
        item
    }
}

impl<I> Source for VisualizerSource<I>
where
    I: Source<Item = f32>,
{
    fn current_frame_len(&self) -> Option<usize> {
        self.input.current_frame_len()
    }
    fn channels(&self) -> u16 {
        self.input.channels()
    }
    fn sample_rate(&self) -> u32 {
        self.input.sample_rate()
    }
    fn total_duration(&self) -> Option<Duration> {
        self.input.total_duration()
    }
    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        let res = self.input.try_seek(pos);
        // Al hacer seek limpiamos el buffer pa no mandar samples viejos al visualizador
        if res.is_ok() {
            self.frame_index = 0;
            self.channel_index = 0;
            self.sample_sum = 0.0;
            self.frame.left_peak = 0.0;
            self.frame.right_peak = 0.0;
        }
        res
    }
}

// Número complejo mínimo pa el FFT — solo lo que necesitamos, sin deps externas
#[derive(Clone, Copy, Debug)]
struct Complex {
    re: f32,
    im: f32,
}

impl Complex {
    fn new(re: f32, im: f32) -> Self {
        Self { re, im }
    }
    fn add(self, other: Self) -> Self {
        Self::new(self.re + other.re, self.im + other.im)
    }
    fn sub(self, other: Self) -> Self {
        Self::new(self.re - other.re, self.im - other.im)
    }
    fn mul(self, other: Self) -> Self {
        Self::new(
            self.re * other.re - self.im * other.im,
            self.re * other.im + self.im * other.re,
        )
    }
}

// FFT Cooley-Tukey Radix-2 in-place — el input tiene que ser potencia de 2
fn fft(input: &mut [Complex]) {
    let n = input.len();
    if n <= 1 {
        return;
    }

    // Iterative radix-2 transform: no recursive heap allocations per visualizer frame.
    debug_assert!(n.is_power_of_two());
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 { j ^= bit; bit >>= 1; }
        j ^= bit;
        if i < j { input.swap(i, j); }
    }
    let mut width = 2;
    while width <= n {
        let angle = -2.0 * std::f32::consts::PI / width as f32;
        let step = Complex::new(angle.cos(), angle.sin());
        for block in input.chunks_exact_mut(width) {
            let mut rotation = Complex::new(1.0, 0.0);
            for k in 0..width / 2 {
                let even = block[k];
                let odd = block[k + width / 2].mul(rotation);
                block[k] = even.add(odd);
                block[k + width / 2] = even.sub(odd);
                rotation = rotation.mul(step);
            }
        }
        width *= 2;
    }
}

// Temporary failures (offline, timeouts, rate limits) are retried with a growing delay
// while the same track keeps playing, so lyrics appear once the service recovers.
const LYRICS_RETRY_DELAYS_SECS: [u64; 4] = [5, 15, 30, 60];

fn fetch_lyrics_with_retries(
    state: &Arc<Mutex<AudioSharedState>>,
    is_current: &dyn Fn() -> bool,
    title: &str,
    artist: Option<&str>,
    album: Option<&str>,
    duration: Option<u64>,
    synced_only: bool,
) {
    let max_attempts = LYRICS_RETRY_DELAYS_SECS.len() as u8;
    let mut attempt = 0u8;
    loop {
        let result = fetch_lyrics_online(title, artist, album, duration, synced_only, is_current);
        if !is_current() {
            return;
        }
        let error = match result {
            Ok(Some(text)) => {
                let mut st = state.lock().unwrap();
                if let Some(ref mut m) = st.metadata {
                    m.lyrics = Some(text.clone());
                }
                st.lyrics_state = LyricsState::Found(text);
                return;
            }
            // When upgrading local plain lyrics, keep showing them.
            Ok(None) if synced_only => return,
            Ok(None) => {
                state.lock().unwrap().lyrics_state = LyricsState::NotFound;
                return;
            }
            Err(_) if synced_only => return,
            Err(error) => error,
        };
        let Some(&base) = LYRICS_RETRY_DELAYS_SECS.get(attempt as usize) else {
            state.lock().unwrap().lyrics_state = LyricsState::Error(error.message);
            return;
        };
        attempt += 1;
        let delay = error
            .retry_after
            .unwrap_or_default()
            .max(Duration::from_secs(base))
            .min(Duration::from_secs(300));
        let retry_at = Instant::now() + delay;
        state.lock().unwrap().lyrics_state = LyricsState::Retrying {
            message: error.message,
            retry_at,
            attempt,
            max_attempts,
        };
        while Instant::now() < retry_at {
            if !is_current() {
                return;
            }
            thread::sleep(Duration::from_millis(250));
        }
        if !is_current() {
            return;
        }
        state.lock().unwrap().lyrics_state = LyricsState::Fetching;
    }
}

#[cfg(test)]
mod performance_tests {
    use super::*;
    use rodio::buffer::SamplesBuffer;

    #[test]
    fn full_visualizer_queue_preserves_every_audio_sample() {
        let samples: Vec<f32> = (0..8192).map(|i| (i as f32 * 0.01).sin()).collect();
        let (tx, rx) = sync_channel(2);
        let source = SamplesBuffer::new(2, 44100, samples.clone());
        let output: Vec<_> = VisualizerSource::new(source, tx).collect();
        assert_eq!(output, samples);
        assert_eq!(rx.try_iter().count(), 2);
    }

    #[test]
    fn visualizer_mixes_channels_and_measures_peaks() {
        let samples = [0.5f32, -0.25].repeat(512);
        let (tx, rx) = sync_channel(2);
        let source = SamplesBuffer::new(2, 44100, samples);
        let _ = VisualizerSource::new(source, tx).count();
        let frame = rx.try_recv().unwrap();
        assert_eq!(frame.samples, [0.125; 512]);
        assert_eq!(frame.left_peak, 0.5);
        assert_eq!(frame.right_peak, 0.25);
    }

    #[test]
    fn fft_matches_direct_transform() {
        let input: Vec<_> = (0..64).map(|i| Complex::new((i as f32 * 0.7).sin(), 0.0)).collect();
        let mut actual = input.clone();
        fft(&mut actual);
        for (k, result) in actual.iter().enumerate() {
            let mut expected = Complex::new(0.0, 0.0);
            for (i, sample) in input.iter().enumerate() {
                let angle = -2.0 * std::f32::consts::PI * k as f32 * i as f32 / input.len() as f32;
                expected = expected.add(sample.mul(Complex::new(angle.cos(), angle.sin())));
            }
            assert!((result.re - expected.re).abs() < 0.001);
            assert!((result.im - expected.im).abs() < 0.001);
        }
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    #[test]
    fn dropping_engine_releases_the_worker_and_shared_state() {
        let (tx, _rx) = channel();
        let engine = AudioEngine::new(tx, 0, RepeatMode::Off, false, 0.88);
        let weak = Arc::downgrade(&engine.shared_state);
        drop(engine);
        let started = Instant::now();
        while weak.strong_count() != 0 && started.elapsed() < Duration::from_secs(3) {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(weak.strong_count(), 0, "Audio worker retained state after shutdown");
    }
}
