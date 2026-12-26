//! The `transport` example's player, on the fake device.

#[path = "../../examples/transport/player.rs"]
mod player;

use crate::fake::FakeCard;
use player::Player;
use std::time::Duration;
use tutti_cpal::tutti_audio_device::StreamConfig;
use tutti_cpal::tutti_audio_device::tutti_buffers::{ChannelMap, SampleFormat};
use tutti_cpal::tutti_audio_device::tutti_graph::SampleRate;
use tutti_timeline::{At, Command, LoopRegion, StopMode};
use tutti_units::{Beat, Frame};

/// The frames of each callback.
const PERIOD: usize = 480;
/// The frames of a beat at 120 a minute.
const BEAT: usize = 24_000;

struct TestPlayer {
    card: FakeCard,
    player: Player,
    heard: Vec<f32>,
}

impl TestPlayer {
    fn new() -> Self {
        let card = FakeCard::new();
        card.set_buffer_size(PERIOD as u32);
        let config = StreamConfig {
            channels: ChannelMap::MONO,
            sample_rate: SampleRate::HZ_48000,
            format: SampleFormat::F32,
            buffer_size: None,
        };
        let player = Player::open(&card.to_device(), config).unwrap();
        Self {
            card,
            player,
            heard: Vec::new(),
        }
    }

    /// `callbacks` callbacks, the app's tick after each.
    fn run(&mut self, callbacks: usize) {
        for _ in 0..callbacks {
            let mut buffer = [0.0_f32; PERIOD];
            self.card
                .call_output(&mut buffer, Duration::ZERO, Duration::ZERO);
            self.heard.extend_from_slice(&buffer);
            self.player.tick();
        }
    }

    /// The first frame at or after `from` that is not silent.
    fn onset(&self, from: usize) -> usize {
        from + self.heard[from..]
            .iter()
            .position(|&value| value != 0.0)
            .unwrap()
    }
}

/// A click's first sample is where its sine starts, so it may be silent.
fn starts_on(onset: usize, frame: usize) -> bool {
    (frame..frame + 3).contains(&onset)
}

#[test]
fn a_command_takes_effect_one_callback_after_the_newest_frame() {
    let mut app = TestPlayer::new();
    app.player
        .send(Command::Play { at: At::NextBlock })
        .unwrap();
    app.run(120);
    let first = app.onset(0);
    assert!(starts_on(first, PERIOD), "{first}");
    let second = app.onset(PERIOD + BEAT / 2);
    assert!(starts_on(second, PERIOD + BEAT), "{second}");

    // While playing: a stop, then a play from beat 0 once the last click has rung out.
    let stop = Command::Stop {
        at: At::NextBlock,
        mode: StopMode::Stop,
    };
    app.player.send(stop).unwrap();
    app.run(100);
    let sent = app.heard.len();
    app.player
        .send(Command::Play { at: At::NextBlock })
        .unwrap();
    app.run(20);
    let again = app.onset(sent - 50 * PERIOD);
    assert!(starts_on(again, sent + PERIOD), "{again} {sent}");
    // Each change here is due on the first frame of a callback, and was followed on it.
    assert_eq!(app.player.late_changes(), 0);
    assert_eq!(app.player.status().next_frame.get(), app.heard.len() as u64);
}

#[test]
fn an_app_that_ticks_can_send_more_commands_than_the_queue_holds() {
    let mut app = TestPlayer::new();
    let region = LoopRegion::new(Beat::new(0.0), Beat::new(4.0)).unwrap();
    for number in 0..100 {
        let command = Command::Loop {
            region: (number % 2 == 0).then_some(region),
            at: At::NextBlock,
        };
        app.player.send(command).unwrap();
        app.run(2);
    }
    assert_eq!(app.player.late_changes(), 0);
}

#[test]
fn a_command_timed_at_a_frame_reaches_the_clicks_on_it() {
    let mut app = TestPlayer::new();
    let frame = 3 * PERIOD + 100;
    let at = At::Frame(Frame::new(frame as u64));
    app.player.send(Command::Play { at }).unwrap();
    app.run(20);
    let first = app.onset(0);
    assert!(starts_on(first, frame), "{first}");
    assert_eq!(app.player.late_changes(), 0);
}
