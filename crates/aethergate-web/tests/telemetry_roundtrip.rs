//! End-to-end lock-free telemetry roundtrip test combining `aethergate_web::SabTransportRing`
//! + `WebRunner` with `runecraft_core::meter::MeterSnapshotRing`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

use aethergate::{Granted, Io, Process};
use aethergate_web::{SabTransportRing, WebRunner};
use runecraft_core::meter::{MeterSnapshot, MeterSnapshotRing};

struct MeteredToneProcess {
    phase: u64,
    ring_out: Arc<SabTransportRing>,
    meters: Arc<MeterSnapshotRing>,
}

impl Process for MeteredToneProcess {
    fn prepare(&mut self, _granted: &Granted) {}

    fn process(&mut self, io: &mut Io<'_>) {
        let frames = io.frames;
        let channels = io.channels;
        let mut peak = 0.0f32;
        let mut sum_sq = 0.0f32;

        for i in 0..frames {
            let amp = ((self.phase + i as u64) % 64) as f32 / 64.0 * 0.5;
            peak = peak.max(amp);
            sum_sq += amp * amp;
            let base = i * channels;
            for ch in 0..channels {
                io.output[base + ch] = amp;
            }
        }

        self.phase += frames as u64;
        let pushed = self
            .ring_out
            .push_interleaved(&io.output[..frames * channels]);
        assert_eq!(
            pushed,
            frames * channels,
            "SAB transport ring must not overflow"
        );

        let rms = (sum_sq / frames.max(1) as f32).sqrt();
        let ok = self.meters.push(MeterSnapshot {
            frame: self.phase,
            peak,
            rms,
        });
        assert!(ok, "MeterSnapshotRing must not overflow");
    }
}

#[test]
fn sab_transport_and_meter_snapshot_ring_roundtrip() {
    let rate = 48_000u32;
    let quantum = 128usize;
    let channels = 2usize;
    let total_quanta = 64usize;

    let sab = Arc::new(SabTransportRing::new(quantum * channels * 16));
    let meters = Arc::new(MeterSnapshotRing::new(32));
    let done = Arc::new(AtomicBool::new(false));
    // Quanta the reader has taken from both rings.
    let taken = Arc::new(AtomicUsize::new(0));

    let sab_reader = Arc::clone(&sab);
    let meters_reader = Arc::clone(&meters);
    let done_reader = Arc::clone(&done);
    let taken_reader = Arc::clone(&taken);

    let consumer = thread::spawn(move || {
        let mut audio_out = Vec::with_capacity(total_quanta * quantum * channels);
        let mut snapshots = Vec::with_capacity(total_quanta);
        let mut tmp = [0.0f32; 256];

        loop {
            let n = sab_reader.pop_interleaved(&mut tmp);
            if n > 0 {
                audio_out.extend_from_slice(&tmp[..n]);
            }
            while let Some(snap) = meters_reader.pop() {
                snapshots.push(snap);
            }
            let whole = (audio_out.len() / (quantum * channels)).min(snapshots.len());
            taken_reader.store(whole, Ordering::Release);
            if done_reader.load(Ordering::Acquire)
                && audio_out.len() == total_quanta * quantum * channels
                && snapshots.len() == total_quanta
            {
                break;
            }
            thread::yield_now();
        }
        (audio_out, snapshots)
    });

    let proc = MeteredToneProcess {
        phase: 0,
        ring_out: Arc::clone(&sab),
        meters: Arc::clone(&meters),
    };
    let mut web = WebRunner::new(Box::new(proc), rate, channels as u16, quantum as u32);

    let mut expected_audio = Vec::with_capacity(total_quanta * quantum * channels);
    for sent in 0..total_quanta {
        // Wait for the reader when it is half a ring behind. An overflow would panic inside the callback, where it is
        // caught and the samples are lost, and the reader would then wait for them for ever.
        while sent - taken.load(Ordering::Acquire) >= 8 {
            thread::yield_now();
        }
        assert_eq!(web.render_quantum(quantum), quantum);
        let ch0 = web.planar_out_channel(0, quantum).unwrap();
        let ch1 = web.planar_out_channel(1, quantum).unwrap();
        for i in 0..quantum {
            expected_audio.push(ch0[i]);
            expected_audio.push(ch1[i]);
        }
        thread::yield_now();
    }
    done.store(true, Ordering::Release);

    let (received_audio, snapshots) = consumer.join().expect("consumer thread succeeds");
    assert_eq!(received_audio, expected_audio);
    assert_eq!(snapshots.len(), total_quanta);
    assert_eq!(meters.dropped(), 0);

    for (idx, snap) in snapshots.iter().enumerate() {
        assert_eq!(snap.frame, ((idx + 1) * quantum) as u64);
        assert!(snap.peak > 0.45 && snap.peak <= 0.5);
        assert!(snap.rms > 0.2 && snap.rms < snap.peak);
    }
}
