//! Network packets -> jitter buffer -> decode -> mixer track, one thread per audio subscription.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use brp_codec::{AudioDecoder, AudioFrame};
use brp_net::ReceivedFrame;
use brp_proto::EncodedFrame;
use brp_proto::constants::{
    AUDIO_CHANNELS, AUDIO_PACKET_DURATION, AUDIO_SAMPLE_RATE, MIXER_TRACK_CUSHION,
};
use tokio::runtime::Handle;
use tokio::sync::mpsc::Receiver;

use crate::jitter::{JitterBuffer, Slot};
use crate::mixer::Track;

#[derive(Default)]
pub struct AudioViewerStats {
    pub packets_received: AtomicU64,
    pub late: AtomicU64,
    pub trimmed: AtomicU64,
}

pub struct AudioViewer {
    stop: Arc<AtomicBool>,
    ended: Option<Receiver<()>>,
    thread: Option<JoinHandle<()>>,
}

impl AudioViewer {
    pub fn start(
        runtime: Handle,
        packets: Receiver<ReceivedFrame>,
        decoder: Box<dyn AudioDecoder>,
        track: Track,
        stats: Arc<AudioViewerStats>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (ended_tx, ended_rx) = tokio::sync::mpsc::channel(1);
        let worker = DecodeLoop {
            runtime,
            packets,
            decoder,
            track,
            stats,
            stop: stop.clone(),
            _ended: ended_tx,
        };
        let thread = thread::Builder::new()
            .name("brp-audio-decode".into())
            .spawn(move || worker.run())
            .expect("spawning a thread only fails when the system is out of resources");
        Self {
            stop,
            ended: Some(ended_rx),
            thread: Some(thread),
        }
    }

    /// Closes once the decode thread has exited. Before `stop`, that means the publisher's packet
    /// stream closed, which is how a watch learns its audio is gone. Yields `None` after the first
    /// call, since the channel is handed to whoever waits on it.
    pub fn take_ended(&mut self) -> Option<Receiver<()>> {
        self.ended.take()
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for AudioViewer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct DecodeLoop {
    runtime: Handle,
    packets: Receiver<ReceivedFrame>,
    decoder: Box<dyn AudioDecoder>,
    track: Track,
    stats: Arc<AudioViewerStats>,
    stop: Arc<AtomicBool>,
    /// Never sent on: dropping it with the thread is what signals the end.
    _ended: tokio::sync::mpsc::Sender<()>,
}

impl DecodeLoop {
    fn run(mut self) {
        let _runtime = self.runtime.enter();
        let mut jitter = JitterBuffer::new(Instant::now());
        // One slot is played per packet duration, on a fixed cadence so the track fills at the
        // rate the device drains it.
        let mut next_tick = Instant::now() + AUDIO_PACKET_DURATION;
        // False while the jitter buffer is priming; the first packet of every run pre-rolls the
        // cushion so the device never asks for more than the track holds.
        let mut primed = false;
        while !self.stop.load(Ordering::Relaxed) {
            let wait = next_tick.saturating_duration_since(Instant::now());
            match self
                .runtime
                .block_on(tokio::time::timeout(wait, self.packets.recv()))
            {
                Ok(Some(frame)) => {
                    self.stats.packets_received.fetch_add(1, Ordering::Relaxed);
                    jitter.push(
                        EncodedFrame {
                            seq: frame.header.seq,
                            capture_ts_us: frame.header.capture_ts_us,
                            keyframe: true,
                            data: frame.payload,
                        },
                        Instant::now(),
                    );
                    self.stats.late.store(jitter.late(), Ordering::Relaxed);
                    self.stats
                        .trimmed
                        .store(jitter.trimmed(), Ordering::Relaxed);
                    // A ready receiver can win even a zero-duration timeout.
                    if Instant::now() < next_tick {
                        continue;
                    }
                }
                Ok(None) => break,
                Err(_elapsed) => {}
            }
            next_tick += AUDIO_PACKET_DURATION;
            let slot = jitter.pop(Instant::now());
            self.stats
                .trimmed
                .store(jitter.trimmed(), Ordering::Relaxed);
            play_slot(slot, self.decoder.as_mut(), &self.track, &mut primed);
        }
    }
}

/// Spends one packet duration of playout. Apart from the loop so that a test can drive it on a
/// virtual clock.
fn play_slot(slot: Slot, decoder: &mut dyn AudioDecoder, track: &Track, primed: &mut bool) {
    match slot {
        Slot::Packet(packet) => {
            if !*primed {
                track.prime(cushion_samples(), AudioFrame::FRAME_LEN);
                *primed = true;
            }
            match decoder.decode(&packet) {
                // A decoder can swallow a packet (libopus does on its pre-skip); the slot
                // is spent either way, so the track still owes the device its 20 ms.
                Ok(frames) if frames.is_empty() => {
                    track.push(&AudioFrame::silence(packet.capture_ts_us).samples)
                }
                Ok(frames) => {
                    for frame in frames {
                        track.push(&frame.samples);
                    }
                }
                Err(error) => {
                    tracing::debug!(seq = packet.seq, %error, "audio decode failed");
                    track.push(&AudioFrame::silence(packet.capture_ts_us).samples);
                }
            }
        }
        Slot::Silence => track.push(&AudioFrame::silence(0).samples),
        Slot::Waiting => *primed = false,
    }
}

/// Interleaved samples in one cushion.
fn cushion_samples() -> usize {
    (AUDIO_SAMPLE_RATE as u128 * MIXER_TRACK_CUSHION.as_millis() / 1000) as usize
        * AUDIO_CHANNELS as usize
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use brp_codec::AudioEncoder;
    use brp_codec::fake::{FakeAudioDecoder, FakeAudioEncoder};
    use brp_proto::constants::AUDIO_PRESET_ID;
    use brp_proto::{FrameHeader, FrameKind};
    use tokio::sync::mpsc;

    use super::*;
    use crate::mixer::Mixer;

    fn received(packet: &EncodedFrame) -> ReceivedFrame {
        ReceivedFrame::new(
            FrameHeader {
                live_id: 1,
                preset_id: AUDIO_PRESET_ID,
                kind: FrameKind::Audio,
                seq: packet.seq,
                capture_ts_us: packet.capture_ts_us,
                keyframe: true,
                len: packet.data.len() as u32,
            },
            packet.data.clone(),
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn decoded_audio_reaches_the_track_in_order() {
        let mixer = Mixer::new();
        let track = mixer.add_track([7; 32]);
        let (tx, rx) = mpsc::channel(16);
        let stats = Arc::new(AudioViewerStats::default());
        let viewer = AudioViewer::start(
            Handle::current(),
            rx,
            Box::new(FakeAudioDecoder),
            track.clone(),
            stats.clone(),
        );
        let mut encoder = FakeAudioEncoder::default();
        for i in 0..6u64 {
            let mut frame = AudioFrame::silence(i * 20_000);
            frame.samples.fill(i as f32 / 10.0);
            let packet = encoder.encode(&frame).unwrap().remove(0);
            tx.send(received(&packet)).await.unwrap();
        }
        let wanted = cushion_samples() + 3 * AudioFrame::FRAME_LEN;
        let deadline = Instant::now() + Duration::from_secs(3);
        while track.queued() < wanted && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(track.queued() >= wanted, "queued {}", track.queued());
        let mut cushion = vec![0.0; cushion_samples()];
        mixer.render(&mut cushion);
        assert!(
            cushion.iter().all(|s| *s == 0.0),
            "the first packet is preceded by the cushion"
        );
        let mut out = vec![0.0; AudioFrame::FRAME_LEN];
        mixer.render(&mut out);
        assert!(out.iter().all(|s| *s == 0.0), "packet 0 is silence");
        mixer.render(&mut out);
        assert!((out[0] - 0.1).abs() < 1e-3, "packet 1 follows");
        assert_eq!(stats.packets_received.load(Ordering::Relaxed), 6);
        drop(tx);
        viewer.stop();
    }

    #[test]
    fn reprime_preserves_pending_audio_and_accounts_for_large_callbacks() {
        let mixer = Mixer::new();
        let track = mixer.add_track([1; 32]);
        let mut out = vec![0.0; 4096 * AUDIO_CHANNELS as usize];
        mixer.render(&mut out);
        track.push(&[0.5, 0.5]);
        for _ in 0..2 {
            track.prime(cushion_samples(), AudioFrame::FRAME_LEN);
        }
        assert_eq!(track.queued(), out.len() + AudioFrame::FRAME_LEN);
        mixer.render(&mut out);
        assert_eq!(out[0], 0.5);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_a_viewer_closes_its_receiver_even_while_the_sender_is_live() {
        let (tx, rx) = mpsc::channel(1);
        let viewer = AudioViewer::start(
            Handle::current(),
            rx,
            Box::new(FakeAudioDecoder),
            Mixer::new().add_track([1; 32]),
            Arc::default(),
        );
        drop(viewer);
        tokio::time::timeout(Duration::from_secs(2), tx.closed())
            .await
            .unwrap();
    }

    /// A device buffer larger than one packet is the normal case: cpal's PipeWire host hands the
    /// callback the server quantum, 1024 frames on a stock daemon. Without a cushion in front of
    /// the track, production and consumption both run at 20 ms and callbacks underrun. The clock
    /// is virtual because a busy CI runner stalls a real one for longer than the cushion lasts.
    #[test]
    fn a_device_sized_callback_stops_underrunning_once_the_cushion_is_in() {
        const DEVICE_FRAMES: u64 = 1024;
        const PACKETS: u32 = 60;
        const WARM_UP: Duration = Duration::from_millis(200);

        let mixer = Mixer::new();
        let track = mixer.add_track([3; 32]);
        let start = Instant::now();
        let mut jitter = JitterBuffer::new(start);
        let mut encoder = FakeAudioEncoder::default();
        let mut decoder = FakeAudioDecoder;
        let mut out = vec![0.0f32; (DEVICE_FRAMES * u64::from(AUDIO_CHANNELS)) as usize];
        let (mut renders, mut warm, mut primed, mut audible) = (0u64, None, false, false);
        for seq in 0..PACKETS {
            let now = AUDIO_PACKET_DURATION * seq;
            while Duration::from_micros(
                renders * DEVICE_FRAMES * 1_000_000 / u64::from(AUDIO_SAMPLE_RATE),
            ) < now
            {
                mixer.render(&mut out);
                audible |= out.iter().all(|s| (*s - 0.5).abs() < 1e-3);
                renders += 1;
            }
            if now >= WARM_UP {
                warm.get_or_insert(track.underruns());
            }
            let mut frame = AudioFrame::silence(u64::from(seq) * 20_000);
            frame.samples.fill(0.5);
            jitter.push(encoder.encode(&frame).unwrap().remove(0), start + now);
            play_slot(jitter.pop(start + now), &mut decoder, &track, &mut primed);
        }

        assert_eq!(Some(track.underruns()), warm, "underruns after warm-up");
        assert!(
            audible,
            "a whole callback of the publisher's audio was mixed"
        );
    }
}
