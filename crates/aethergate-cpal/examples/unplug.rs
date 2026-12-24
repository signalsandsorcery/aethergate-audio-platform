//! Pull your headphones out while this plays, and hear whether the speakers stay silent.
//!
//! `cargo run -p aethergate-cpal --example unplug`, with headphones as the system's default output. It plays a quiet tone,
//! asks to be held when its device is lost, and prints what happens. What to do and to hear: `docs/real-devices.md`.

use aethergate::{Direction, Event, EventSink, Granted, Host, Io, OnChange, OpenRequest, Process};
use aethergate_cpal::CpalHost;
use std::time::{Duration, Instant};
use std::{error::Error, io, sync::mpsc, thread};

struct Tone {
    phase: f32,
    step: f32,
}

impl Process for Tone {
    fn prepare(&mut self, granted: &Granted) {
        self.step = 440.0 / granted.rate as f32;
    }

    fn process(&mut self, io: &mut Io<'_>) {
        for frame in io.output.chunks_mut(io.channels) {
            frame.fill(0.05 * (self.phase * std::f32::consts::TAU).sin());
            self.phase = (self.phase + self.step).fract();
        }
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let host = CpalHost::new();
    let (sink, events) = EventSink::channel(64);
    let _watch = host.watch(sink)?;
    let mut request = OpenRequest::new(Direction::Output);
    request.on_change = OnChange::recreate();
    let tone = Tone {
        phase: 0.0,
        step: 0.0,
    };
    let stream = host.open(&request, Box::new(tone))?;
    let name = |granted: &Granted| {
        let all = host.devices().unwrap_or_default();
        let found = all.into_iter().find(|d| d.id == granted.device);
        found.map_or(granted.device.0.clone(), |d| d.name)
    };
    println!("Playing on {}. Pull it out now.", name(&stream.grant()));
    println!("Enter releases a held stream. Ctrl+C ends.");
    let (pressed, enter) = mpsc::channel();
    thread::spawn(move || {
        while io::stdin()
            .read_line(&mut String::new())
            .is_ok_and(|n| n > 0)
        {
            let _ = pressed.send(());
        }
    });
    let began = Instant::now();
    let say = |what: String| println!("{:7.2} s  {what}", began.elapsed().as_secs_f32());
    while !stream.is_stopped() {
        while let Ok(event) = events.try_recv() {
            let Event::Regranted { granted, cause, .. } = event else {
                say(format!("{event:?}"));
                continue;
            };
            let (on, held) = (name(&granted), stream.is_held());
            say(match (held, *cause) {
                (true, _) => format!("HELD on {on}. Nothing may be heard now. Enter plays."),
                (false, Event::DefaultChanged { .. }) => {
                    format!("MOVED to {on}. Right if you chose it, wrong if you pulled a plug.")
                }
                (false, cause) => format!("Opened again on {on}, because of {cause:?}."),
            });
            if let Some(why) = granted.fallback {
                say(format!("Note: {why}"));
            }
        }
        if enter.try_recv().is_ok() && stream.is_held() {
            stream.release_hold();
            say("Released. It plays now.".into());
        }
        thread::sleep(Duration::from_millis(20));
    }
    say(format!("Ended by {:?}", stream.ended_by()));
    stream.close();
    Ok(())
}
