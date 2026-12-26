//! The microphone, and where speech begins and ends in what it hears.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use tokio::sync::{mpsc, oneshot};
use webrtc_vad::{SampleRate, VadMode};

const MIC_RATE: usize = 16000;
const MIC_CHUNK_BYTES: usize = MIC_RATE * 40 / 1000 * 2;
const VAD_FRAME_BYTES: usize = MIC_RATE * 20 / 1000 * 2; // 20 ms of 16-bit mono
const START_FRAMES: u32 = 2; // voiced frames in a row that start speech
const END_SILENCE_FRAMES: u32 = 14; // 280 ms: snappy clause commit so the agent starts acting while you pause between clauses
const MAX_SPEECH_BYTES: usize = MIC_RATE * 2 * 60;

#[derive(Debug, Clone, PartialEq)]
pub enum MicError {
    /// There is no microphone, or Windows does not let DeskSurf use it.
    Unavailable(String),
    /// It stopped working, for example because it was unplugged.
    Lost,
}

impl fmt::Display for MicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(reason) => write!(f, "no microphone: {reason}"),
            Self::Lost => f.write_str("the microphone stopped working"),
        }
    }
}

/// The default microphone while it is on, as 16 kHz 16-bit mono in chunks of 40 ms.
pub struct Mic {
    chunks: mpsc::UnboundedReceiver<Vec<u8>>,
    off: Arc<AtomicBool>,
}

impl Mic {
    /// Turns the microphone on.
    pub async fn open() -> Result<Self, MicError> {
        let (sender, chunks) = mpsc::unbounded_channel();
        let (started, ready) = oneshot::channel();
        let off = Arc::new(AtomicBool::new(false));
        let mic = Self { chunks, off: off.clone() };
        thread::spawn(move || {
            let mut pending = Vec::new();
            wasapi::capture(started, |pcm| {
                pending.extend_from_slice(pcm);
                while pending.len() >= MIC_CHUNK_BYTES {
                    let rest = pending.split_off(MIC_CHUNK_BYTES);
                    let _ = sender.send(std::mem::replace(&mut pending, rest)); // nobody listens once it is off
                }
                !off.load(Ordering::Acquire)
            });
        });
        ready.await.unwrap_or(Err(MicError::Lost))?;
        Ok(mic)
    }

    pub async fn next(&mut self) -> Result<Vec<u8>, MicError> {
        self.chunks.recv().await.ok_or(MicError::Lost)
    }

    /// A microphone that hears these chunks and then breaks, or stays silent while the sender is kept.
    #[cfg(test)]
    pub fn fake(chunks: mpsc::UnboundedReceiver<Vec<u8>>) -> Self {
        Self { chunks, off: Arc::default() }
    }
}

impl Drop for Mic {
    fn drop(&mut self) {
        self.off.store(true, Ordering::Release);
    }
}

mod wasapi {
    use tokio::sync::oneshot;
    use windows::core::{Owned, Result};
    use windows::Win32::Foundation::WAIT_FAILED;
    use windows::Win32::Media::Audio::{
        eCapture, eConsole, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX, WAVE_FORMAT_PCM,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    use super::{MicError, MIC_RATE};

    const FRAME_BYTES: usize = 2;
    const BUFFER_100NS: i64 = 2_000_000; // 200 ms, so that a busy PC loses nothing
    // Windows signals every few milliseconds. Without a signal, look whether the device is still there.
    const SIGNAL_MS: u32 = 1000;

    /// Captures until heard returns false or the device fails. Tells started how the start went.
    pub fn capture(started: oneshot::Sender<std::result::Result<(), MicError>>, heard: impl FnMut(&[u8]) -> bool) {
        // SAFETY: COM is initialised for this thread, and left again once every COM object of run is gone.
        unsafe {
            let initialised = CoInitializeEx(None, COINIT_MULTITHREADED);
            let mut started = Some(started);
            if let (Err(error), Some(started)) = (run(&mut started, heard), started) {
                let _ = started.send(Err(MicError::Unavailable(error.message())));
            }
            if initialised.is_ok() {
                CoUninitialize();
            }
        }
    }

    /// SAFETY: COM must be initialised on this thread.
    unsafe fn run(
        started: &mut Option<oneshot::Sender<std::result::Result<(), MicError>>>,
        mut heard: impl FnMut(&[u8]) -> bool,
    ) -> Result<()> {
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 1,
            nSamplesPerSec: MIC_RATE as u32,
            nAvgBytesPerSec: (MIC_RATE * FRAME_BYTES) as u32,
            nBlockAlign: FRAME_BYTES as u16,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        // Windows converts from whatever the device delivers.
        let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        // SAFETY: every pointer outlives the call it is passed to. The event is closed after the client that signals
        // it has stopped. GetBuffer yields `frames` frames of the format above, valid until ReleaseBuffer.
        unsafe {
            let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let client: IAudioClient = devices.GetDefaultAudioEndpoint(eCapture, eConsole)?.Activate(CLSCTX_ALL, None)?;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_100NS, 0, &format, None)?;
            let arrived = Owned::new(CreateEventW(None, false, false, None)?);
            client.SetEventHandle(*arrived)?;
            let packets: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            if let Some(started) = started.take() {
                let _ = started.send(Ok(()));
            }
            let mut listening = true;
            while listening {
                if WaitForSingleObject(*arrived, SIGNAL_MS) == WAIT_FAILED {
                    break;
                }
                listening = heard(&[]);
                while listening && packets.GetNextPacketSize()? > 0 {
                    let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
                    packets.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    let bytes = frames as usize * FRAME_BYTES;
                    listening = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        heard(&vec![0; bytes])
                    } else {
                        heard(std::slice::from_raw_parts(data, bytes))
                    };
                    packets.ReleaseBuffer(frames)?;
                }
            }
            client.Stop()
        }
    }
}

/// Tells speech from other sounds, 20 ms at a time.
pub trait Vad {
    fn is_speech(&mut self, frame: &[u8]) -> bool;
}

pub struct WebRtcVad(webrtc_vad::Vad);

impl Default for WebRtcVad {
    fn default() -> Self {
        Self(webrtc_vad::Vad::new_with_rate_and_mode(SampleRate::Rate16kHz, VadMode::Aggressive))
    }
}

fn samples(pcm: &[u8]) -> Vec<i16> {
    pcm.chunks_exact(2).map(|bytes| i16::from_le_bytes([bytes[0], bytes[1]])).collect()
}

impl Vad for WebRtcVad {
    fn is_speech(&mut self, frame: &[u8]) -> bool {
        self.0.is_voice_segment(&samples(frame)).unwrap_or(false) // it only refuses frames of another length
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SpeechEvent {
    /// Speech has begun, with the audio of its beginning.
    Start(Vec<u8>),
    Audio(Vec<u8>),
    /// A pause.
    End,
}

pub struct SpeechEvents<V> {
    vad: V,
    previous: Vec<u8>,
    speaking: bool,
    length: usize,
    voiced: u32,
    silence: u32,
}

impl<V: Vad> SpeechEvents<V> {
    pub fn new(vad: V) -> Self {
        Self { vad, previous: Vec::new(), speaking: false, length: 0, voiced: 0, silence: 0 }
    }

    pub fn feed(&mut self, chunk: &[u8]) -> Vec<SpeechEvent> {
        let mut events = Vec::new();
        for frame in chunk.chunks_exact(VAD_FRAME_BYTES) {
            let speech = self.vad.is_speech(frame);
            if !self.speaking {
                self.voiced = if speech { self.voiced + 1 } else { 0 };
                if self.voiced == START_FRAMES {
                    self.speaking = true;
                    self.silence = 0;
                    let start = [self.previous.as_slice(), frame].concat();
                    self.length = start.len();
                    events.push(SpeechEvent::Start(start));
                }
                self.previous = frame.to_vec();
                continue;
            }
            self.length += frame.len();
            events.push(SpeechEvent::Audio(frame.to_vec()));
            self.silence = if speech { 0 } else { self.silence + 1 };
            if self.silence >= END_SILENCE_FRAMES || self.length >= MAX_SPEECH_BYTES {
                self.speaking = false;
                self.previous.clear();
                self.voiced = 0;
                events.push(SpeechEvent::End);
            }
        }
        events
    }
}

/// A WAV file of what the microphone heard.
pub fn wav(pcm: &[u8]) -> Vec<u8> {
    let (rate, size) = (MIC_RATE as u32, pcm.len() as u32);
    let mut file = Vec::with_capacity(44 + pcm.len());
    file.extend(b"RIFF");
    file.extend((36 + size).to_le_bytes());
    file.extend(b"WAVEfmt ");
    file.extend(16u32.to_le_bytes());
    file.extend([1u16, 1].map(u16::to_le_bytes).concat()); // PCM, one channel
    file.extend([rate, rate * 2].map(u32::to_le_bytes).concat());
    file.extend([2u16, 16].map(u16::to_le_bytes).concat()); // bytes per frame, bits per sample
    file.extend(b"data");
    file.extend(size.to_le_bytes());
    file.extend(pcm);
    file
}

const KERNEL_HALF: isize = 7;

// A windowed sinc that keeps what a 16 kHz recording holds, at three times that rate.
fn resample_kernel() -> Vec<f32> {
    use std::f64::consts::PI;
    let size = 2 * KERNEL_HALF + 1;
    let taps: Vec<f64> = (0..size).map(|i| {
        let t = PI * (i - KERNEL_HALF) as f64 / 3.0;
        let sinc = if t == 0.0 { 1.0 } else { t.sin() / t };
        sinc * (0.5 - 0.5 * (2.0 * PI * i as f64 / (size - 1) as f64).cos())
    }).collect();
    let gain = 3.0 / taps.iter().sum::<f64>();
    taps.into_iter().map(|tap| (tap * gain) as f32).collect()
}

/// 16 kHz to the 24 kHz that OpenAI's realtime sessions take.
pub fn to_realtime_rate(pcm: &[u8]) -> Vec<u8> {
    let (samples, kernel) = (samples(pcm), resample_kernel());
    // Three output positions for every input sample, of which every second one is kept.
    let filtered = |n: isize| -> f32 {
        let first = (n - KERNEL_HALF + 2).div_euclid(3).max(0);
        let last = ((n + KERNEL_HALF) / 3).min(samples.len() as isize - 1);
        (first..=last).map(|i| f32::from(samples[i as usize]) * kernel[(n + KERNEL_HALF - 3 * i) as usize]).sum()
    };
    (0..samples.len() * 3 / 2)
        .flat_map(|i| (filtered(2 * i as isize).round_ties_even() as i16).to_le_bytes())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::testing::golden;

    /// Answers with a script of 0 and 1, whose last digit repeats.
    struct ScriptedVad(Vec<u8>, usize);

    impl Vad for ScriptedVad {
        fn is_speech(&mut self, _: &[u8]) -> bool {
            let answer = self.0[self.1.min(self.0.len() - 1)];
            self.1 += 1;
            answer == b'1'
        }
    }

    fn events(script: String, frames: usize) -> Vec<SpeechEvent> {
        let mut events = SpeechEvents::new(ScriptedVad(script.into_bytes(), 0));
        events.feed(&vec![0; frames * VAD_FRAME_BYTES])
    }

    #[test]
    fn speech_starts_after_two_voiced_frames_and_ends_after_fourteen_silent_ones() {
        // one silent, two voiced (speech starts on the second), one silent, five voiced, fourteen silent
        let script = format!("0110{}{}", "1".repeat(5), "0".repeat(14));
        let out = events(script.clone(), 23);
        assert!(matches!(&out[0], SpeechEvent::Start(audio) if audio.len() == 2 * VAD_FRAME_BYTES));
        assert_eq!(out.iter().filter(|event| matches!(event, SpeechEvent::Audio(_))).count(), 20);
        assert_eq!(out.last(), Some(&SpeechEvent::End));
        assert!(!events(script, 22).contains(&SpeechEvent::End));
        assert_eq!(events("0101010".into(), 7), []);
    }

    #[test]
    fn speech_is_cut_at_sixty_seconds() {
        let frames = MAX_SPEECH_BYTES / VAD_FRAME_BYTES;
        assert!(!events("1".into(), frames - 1).contains(&SpeechEvent::End));
        assert_eq!(events("1".into(), frames).last(), Some(&SpeechEvent::End));
    }

    #[test]
    fn silence_is_not_speech() {
        assert_eq!(SpeechEvents::new(WebRtcVad::default()).feed(&vec![0; 50 * VAD_FRAME_BYTES]), []);
    }

    #[test]
    fn resampling_matches_the_python_worker() {
        let out = to_realtime_rate(&golden("resample_in.bin"));
        let expected = golden("resample_out.bin");
        assert_eq!(out.len(), expected.len());
        assert!(samples(&out).iter().zip(samples(&expected)).all(|(a, b)| a.abs_diff(b) <= 1));
        assert_eq!(to_realtime_rate(&[0; 640]).len(), 960); // 20 ms stay 20 ms
        assert_eq!(to_realtime_rate(&[]), Vec::<u8>::new());
    }

    #[test]
    fn loud_audio_is_clipped_not_wrapped() {
        let square: Vec<u8> = (0..320).flat_map(|i| (if i / 20 % 2 == 0 { i16::MAX } else { i16::MIN }).to_le_bytes()).collect();
        let out = samples(&to_realtime_rate(&square));
        assert!(out.contains(&i16::MAX) && out.contains(&i16::MIN));
    }

    #[test]
    fn wav_matches_the_python_worker() {
        assert_eq!(wav(&golden("resample_in.bin")[..320]), golden("wav.bin"));
    }
}
