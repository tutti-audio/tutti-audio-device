//! What a stream reports.

use crate::fake::FakeCard;
use crate::setup::{Signal, TestOutput, play, ramp_signal, speaker_key};
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Waker};
use tutti_cpal::cpal::{Error, ErrorKind};
use tutti_cpal::tutti_audio_device::tutti_buffers::SampleFormat;
use tutti_cpal::tutti_audio_device::tutti_graph::ChannelMap;
use tutti_cpal::tutti_audio_device::{DeviceErrorKind, Event, Routing};
use tutti_rt_notify::{Listener, Notifiers};

fn front_routing() -> Routing {
    Routing::new().connect(speaker_key(), 0, 0)
}

fn loss_and_kind(event: Option<Event>) -> (bool, DeviceErrorKind) {
    match event {
        Some(Event::Lost(error)) => (true, error.kind()),
        Some(Event::Notice(error)) => (false, error.kind()),
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_error_is_a_loss_a_notice_or_a_counted_dropout() {
    let playing = play(
        ChannelMap::MONO,
        ramp_signal(),
        1,
        SampleFormat::F32,
        front_routing(),
    );
    assert!(playing.output.next_event().is_none());
    for (error, lost) in [
        (ErrorKind::DeviceNotAvailable, DeviceErrorKind::NotAvailable),
        (ErrorKind::StreamInvalidated, DeviceErrorKind::Invalidated),
        (
            ErrorKind::HostUnavailable,
            DeviceErrorKind::SystemNotAvailable,
        ),
    ] {
        // A stream is lost once, so each loss is a stream of its own.
        let playing = play(
            ChannelMap::MONO,
            ramp_signal(),
            1,
            SampleFormat::F32,
            front_routing(),
        );
        playing.card.call_error(Error::new(error));
        assert_eq!(loss_and_kind(playing.output.next_event()), (true, lost));
    }
    for (error, notice) in [
        (ErrorKind::DeviceChanged, DeviceErrorKind::Moved),
        (ErrorKind::RealtimeDenied, DeviceErrorKind::RealtimeDenied),
        (ErrorKind::BackendError, DeviceErrorKind::Other),
    ] {
        playing.card.call_error(Error::new(error));
        assert_eq!(loss_and_kind(playing.output.next_event()), (false, notice));
    }
    playing.card.call_error(Error::new(ErrorKind::Xrun));
    playing.card.call_error(Error::new(ErrorKind::Xrun));
    assert!(playing.output.next_event().is_none());
    let status = playing.output.status();
    assert_eq!((status.dropouts, status.events_lost), (2, 0));
}

#[test]
fn a_flood_of_notices_does_not_hide_the_loss() {
    let playing = play(
        ChannelMap::MONO,
        ramp_signal(),
        1,
        SampleFormat::F32,
        front_routing(),
    );
    for _ in 0..100 {
        playing.card.call_error(Error::new(ErrorKind::BackendError));
    }
    playing
        .card
        .call_error(Error::new(ErrorKind::DeviceNotAvailable));
    assert_eq!(playing.output.status().events_lost, 100 - 16);
    assert_eq!(
        loss_and_kind(playing.output.next_event()),
        (true, DeviceErrorKind::NotAvailable)
    );
}

/// A dropout, a reroute and a loss from the thread that renders, inside the data callback.
#[test]
fn an_error_from_inside_the_data_callback_is_taken_without_allocating() {
    let card = FakeCard::new();
    let card_in_callback = card.clone();
    let signal: Signal = Arc::new(move |frame, _| {
        if frame == 0 {
            for kind in [
                ErrorKind::Xrun,
                ErrorKind::DeviceChanged,
                ErrorKind::DeviceNotAvailable,
            ] {
                card_in_callback.call_error(Error::new(kind));
            }
        }
        0.0
    });
    let playing = crate::setup::play_on(
        card,
        ChannelMap::MONO,
        signal,
        1,
        SampleFormat::F32,
        front_routing(),
    );
    let mut buffer = [0.0_f32; 64];
    assert_no_alloc::assert_no_alloc(|| playing.call_output(&mut buffer));
    assert_eq!(playing.output.status().dropouts, 1);
    assert_eq!(
        loss_and_kind(playing.output.next_event()),
        (true, DeviceErrorKind::NotAvailable)
    );
    assert_eq!(
        loss_and_kind(playing.output.next_event()),
        (false, DeviceErrorKind::Moved)
    );
}

/// Whether `listener` was notified since it was last asked.
fn was_notified(listener: &mut Listener) -> bool {
    let mut context = Context::from_waker(Waker::noop());
    pin!(listener.notified()).poll(&mut context).is_ready()
}

#[test]
fn a_report_notifies_and_a_dropout_does_not() {
    let (notifiers, _tick) = Notifiers::new();
    let (notifier, mut listener) = notifiers.notifier();
    let TestOutput { output, card, .. } = play(
        ChannelMap::MONO,
        ramp_signal(),
        1,
        SampleFormat::F32,
        front_routing(),
    );
    // Reported before there is a notifier.
    card.call_error(Error::new(ErrorKind::DeviceChanged));
    let output = output.with_notifier(notifier);
    assert!(was_notified(&mut listener));
    assert!(output.next_event().is_some());
    card.call_error(Error::new(ErrorKind::Xrun));
    assert!(!was_notified(&mut listener));
    card.call_error(Error::new(ErrorKind::DeviceNotAvailable));
    assert!(was_notified(&mut listener));
    assert!(output.next_event().is_some());
    assert!(!output.is_closed());
}

#[test]
fn a_report_notifies_without_allocating() {
    let (notifiers, _tick) = Notifiers::new();
    let (notifier, mut listener) = notifiers.notifier();
    let TestOutput { output, card, .. } = play(
        ChannelMap::MONO,
        ramp_signal(),
        1,
        SampleFormat::F32,
        front_routing(),
    );
    let _output = output.with_notifier(notifier);
    assert!(was_notified(&mut listener));
    let error = Error::new(ErrorKind::DeviceNotAvailable);
    assert_no_alloc::assert_no_alloc(|| card.call_error(error));
    assert!(was_notified(&mut listener));
}

#[test]
#[should_panic(expected = "a notifier already")]
fn a_second_notifier_panics() {
    let (notifiers, _tick) = Notifiers::new();
    let TestOutput { output, .. } = play(
        ChannelMap::MONO,
        ramp_signal(),
        1,
        SampleFormat::F32,
        front_routing(),
    );
    let output = output.with_notifier(notifiers.notifier().0);
    let _ = output.with_notifier(notifiers.notifier().0);
}

#[test]
fn a_stream_is_closed_once_its_callbacks_are_gone_and_keeps_its_last_report() {
    let (notifiers, _tick) = Notifiers::new();
    let (notifier, mut listener) = notifiers.notifier();
    let TestOutput { output, card, .. } = play(
        ChannelMap::MONO,
        ramp_signal(),
        1,
        SampleFormat::F32,
        front_routing(),
    );
    let output = output.with_notifier(notifier);
    card.call_error(Error::new(ErrorKind::DeviceNotAvailable));
    assert!(was_notified(&mut listener));
    assert!(!output.is_closed());
    card.drop_callbacks();
    assert!(was_notified(&mut listener), "closing notifies");
    assert!(output.is_closed());
    assert_eq!(
        loss_and_kind(output.next_event()),
        (true, DeviceErrorKind::NotAvailable)
    );
    assert!(output.next_event().is_none());
}
