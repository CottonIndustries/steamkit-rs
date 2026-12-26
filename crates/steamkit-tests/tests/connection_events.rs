//! Tests for the connection event plumbing in
//! `networking/steam3/i_connection.rs`.
//!
//! The events go through channels, which could drop or reorder them. These
//! tests make sure the ordered stream that drives the protocol does neither,
//! and that it stays bounded when its consumer falls behind.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use steamkit::networking::steam3::disconnected_event_args::DisconnectedEventArgs;
use steamkit::networking::steam3::i_connection::{
    ConnectionEvent, ConnectionEventSenders, CONNECTION_EVENT_CAPACITY,
    CONNECTION_EVENT_QUEUE_CAPACITY,
};
use steamkit::networking::steam3::net_msg_event_args::NetMsgEventArgs;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc::Receiver;

fn end_point() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 27017))
}

fn message(index: u32) -> NetMsgEventArgs {
    NetMsgEventArgs {
        data: index.to_le_bytes().to_vec(),
        end_point: end_point(),
    }
}

fn index_of(event: &ConnectionEvent) -> u32 {
    match event {
        ConnectionEvent::NetMsgReceived(args) => {
            u32::from_le_bytes([args.data[0], args.data[1], args.data[2], args.data[3]])
        }
        other => panic!("expected a message, got {other:?}"),
    }
}

/// Waits until the stream holds a full queue, failing the test after five
/// seconds.
async fn wait_until_full(events: &Receiver<ConnectionEvent>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while events.len() < CONNECTION_EVENT_QUEUE_CAPACITY {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the ordered stream should fill up");
}

/// The scenario that used to lose messages: the connection raises far more
/// events than the broadcast capacity while the subscriber reads none of them.
/// The ordered stream now pauses the producer instead of dropping or
/// reordering anything.
#[tokio::test]
async fn ordered_stream_never_drops_events_when_the_subscriber_falls_behind() {
    let senders = ConnectionEventSenders::with_default_capacity();
    let mut events = senders.subscribe_events();

    let count = (CONNECTION_EVENT_CAPACITY * 50) as u32;
    let producer = {
        let senders = senders.clone();
        tokio::spawn(async move {
            senders.emit_connected().await;
            for index in 0..count {
                senders.emit_net_msg_received(message(index)).await;
            }
            senders
                .emit_disconnected(DisconnectedEventArgs::new(false))
                .await;
        })
    };

    // The producer cannot get more than one full queue ahead of the consumer.
    wait_until_full(&events).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(CONNECTION_EVENT_QUEUE_CAPACITY, events.len());
    assert!(
        !producer.is_finished(),
        "the producer must wait for the subscriber to drain the stream"
    );

    assert_eq!(Some(ConnectionEvent::Connected), events.recv().await);
    for expected in 0..count {
        let event = events.recv().await.expect("the stream ended early");
        assert_eq!(expected, index_of(&event), "events were lost or reordered");
    }
    assert_eq!(
        Some(ConnectionEvent::Disconnected(DisconnectedEventArgs::new(
            false
        ))),
        events.recv().await
    );

    producer.await.expect("the producer task panicked");
}

/// A producer that is faster than its consumer blocks on the full stream; the
/// queue never grows past its capacity and every event still arrives in order.
#[tokio::test]
async fn a_producer_blocks_at_the_queue_capacity() {
    let senders = ConnectionEventSenders::with_default_capacity();
    let mut events = senders.subscribe_events();

    const COUNT: u32 = 500;
    let producer = {
        let senders = senders.clone();
        tokio::spawn(async move {
            for index in 0..COUNT {
                senders.emit_net_msg_received(message(index)).await;
            }
        })
    };

    wait_until_full(&events).await;
    assert_eq!(CONNECTION_EVENT_QUEUE_CAPACITY, events.len());
    assert!(!producer.is_finished());

    for expected in 0..COUNT {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("the consumer should keep receiving while it drains")
            .expect("the stream ended early");
        assert_eq!(expected, index_of(&event));
        assert!(events.len() <= CONNECTION_EVENT_QUEUE_CAPACITY);
    }

    producer.await.expect("the producer task panicked");
}

/// Teardown never waits for queue space: when the ordered stream is full, the
/// stream is closed so the consumer drains what was queued and then sees the
/// end, instead of a disconnect blocking on a consumer that may be waiting for
/// the disconnect itself.
#[tokio::test]
async fn disconnected_closes_a_full_stream_instead_of_blocking() {
    let senders = ConnectionEventSenders::with_default_capacity();
    let mut events = senders.subscribe_events();

    let producer = {
        let senders = senders.clone();
        tokio::spawn(async move {
            for index in 0..CONNECTION_EVENT_QUEUE_CAPACITY as u32 + 1 {
                senders.emit_net_msg_received(message(index)).await;
            }
        })
    };

    wait_until_full(&events).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    // The consumer is not reading; the disconnect must still complete.
    tokio::time::timeout(
        Duration::from_secs(1),
        senders.emit_disconnected(DisconnectedEventArgs::new(false)),
    )
    .await
    .expect("a disconnect must not wait for the stream to drain");

    // Everything queued arrives in order, then the stream ends. The event whose
    // send was already in flight may land before the close because its sender
    // clone was held; the stream never stays open with the disconnect missing.
    let mut delivered = 0u32;
    while let Some(event) = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("the stream must end after a disconnect")
    {
        assert_eq!(delivered, index_of(&event));
        assert!(
            delivered as usize <= CONNECTION_EVENT_QUEUE_CAPACITY,
            "more events than the queue can hold were delivered"
        );
        delivered += 1;
    }
    assert!(
        delivered as usize >= CONNECTION_EVENT_QUEUE_CAPACITY,
        "the queued events must be delivered before the stream ends"
    );

    producer
        .await
        .expect("the producer should finish once the stream drains");
}

/// A `Disconnected` raised while an ordered publish is in flight (here parked
/// on a full first subscriber while the second has room) must not overtake
/// that event for the second subscriber: every stream sees the earlier event
/// and only then ends, never `Disconnected` followed by a message.
#[tokio::test]
async fn disconnected_never_overtakes_an_in_flight_publish() {
    let senders = ConnectionEventSenders::with_default_capacity();
    let mut first = senders.subscribe_events();
    let mut second = senders.subscribe_events();

    // Fill both streams. `first` stays full; `second` gets one slot back.
    for index in 0..CONNECTION_EVENT_QUEUE_CAPACITY as u32 {
        senders.emit_net_msg_received(message(index)).await;
    }
    assert_eq!(
        Some(ConnectionEvent::NetMsgReceived(message(0))),
        second.recv().await
    );
    assert_eq!(CONNECTION_EVENT_QUEUE_CAPACITY, first.len());
    assert_eq!(CONNECTION_EVENT_QUEUE_CAPACITY - 1, second.len());

    // This publish acquires the order lock, hands the event to `first` and
    // parks there because `first` is full. `second` still has room, which is
    // where a concurrent disconnect could overtake the parked event.
    const IN_FLIGHT: u32 = 0xABCD;
    let publisher = {
        let senders = senders.clone();
        tokio::spawn(async move {
            senders.emit_net_msg_received(message(IN_FLIGHT)).await;
        })
    };
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    assert!(
        !publisher.is_finished(),
        "the publisher should be parked on the full stream"
    );
    assert_eq!(CONNECTION_EVENT_QUEUE_CAPACITY - 1, second.len());

    tokio::time::timeout(
        Duration::from_secs(1),
        senders.emit_disconnected(DisconnectedEventArgs::new(false)),
    )
    .await
    .expect("a disconnect must not wait for a parked publish");

    // Drain `first`: the parked publish lands there, then completes on
    // `second`, and then both streams end without a `Disconnected` item.
    let mut first_events = Vec::new();
    while let Some(event) = tokio::time::timeout(Duration::from_secs(5), first.recv())
        .await
        .expect("the first stream must end")
    {
        first_events.push(event);
    }
    publisher.await.expect("the publisher task panicked");

    let mut second_events = Vec::new();
    while let Some(event) = tokio::time::timeout(Duration::from_secs(5), second.recv())
        .await
        .expect("the second stream must end")
    {
        second_events.push(event);
    }

    let expected_first: Vec<ConnectionEvent> = (0..CONNECTION_EVENT_QUEUE_CAPACITY as u32)
        .map(|index| ConnectionEvent::NetMsgReceived(message(index)))
        .chain(std::iter::once(ConnectionEvent::NetMsgReceived(message(
            IN_FLIGHT,
        ))))
        .collect();
    assert_eq!(
        expected_first, first_events,
        "the first subscriber saw the wrong order"
    );

    let expected_second: Vec<ConnectionEvent> = (1..CONNECTION_EVENT_QUEUE_CAPACITY as u32)
        .map(|index| ConnectionEvent::NetMsgReceived(message(index)))
        .chain(std::iter::once(ConnectionEvent::NetMsgReceived(message(
            IN_FLIGHT,
        ))))
        .collect();
    assert_eq!(
        expected_second, second_events,
        "the second subscriber saw the wrong order"
    );
    assert!(
        !second_events
            .iter()
            .any(|event| matches!(event, ConnectionEvent::Disconnected(_))),
        "a disconnect must not overtake the parked event"
    );
}

/// When the stream has room the `Disconnected` event itself is delivered.
#[tokio::test]
async fn disconnected_is_delivered_when_the_stream_has_room() {
    let senders = ConnectionEventSenders::with_default_capacity();
    let mut events = senders.subscribe_events();

    senders.emit_connected().await;
    senders.emit_net_msg_received(message(1)).await;
    senders
        .emit_disconnected(DisconnectedEventArgs::new(true))
        .await;

    assert_eq!(Some(ConnectionEvent::Connected), events.recv().await);
    assert_eq!(1, index_of(&events.recv().await.unwrap()));
    assert_eq!(
        Some(ConnectionEvent::Disconnected(DisconnectedEventArgs::new(
            true
        ))),
        events.recv().await
    );
}

/// The broadcast receivers are still lossy; this documents why nothing in the
/// library uses them to drive the protocol.
#[tokio::test]
async fn broadcast_receiver_lags_where_the_ordered_stream_does_not() {
    let senders = ConnectionEventSenders::with_default_capacity();
    let mut broadcast = senders.subscribe_net_msg_received();
    let mut ordered = senders.subscribe_events();

    let count = (CONNECTION_EVENT_CAPACITY * 2) as u32;
    let producer = {
        let senders = senders.clone();
        tokio::spawn(async move {
            for index in 0..count {
                senders.emit_net_msg_received(message(index)).await;
            }
        })
    };

    for expected in 0..count {
        assert_eq!(expected, index_of(&ordered.recv().await.unwrap()));
    }
    producer.await.expect("the producer task panicked");

    assert!(matches!(broadcast.recv().await, Err(RecvError::Lagged(_))));
}

#[tokio::test]
async fn ordered_stream_keeps_the_order_of_different_event_kinds() {
    let senders = ConnectionEventSenders::with_default_capacity();
    let mut events = senders.subscribe_events();

    senders.emit_connected().await;
    senders.emit_net_msg_received(message(1)).await;
    senders
        .emit_disconnected(DisconnectedEventArgs::new(true))
        .await;
    senders.emit_net_msg_received(message(2)).await;
    senders.emit_connected().await;

    assert_eq!(Some(ConnectionEvent::Connected), events.recv().await);
    assert_eq!(1, index_of(&events.recv().await.unwrap()));
    assert_eq!(
        Some(ConnectionEvent::Disconnected(DisconnectedEventArgs::new(
            true
        ))),
        events.recv().await
    );
    assert_eq!(2, index_of(&events.recv().await.unwrap()));
    assert_eq!(Some(ConnectionEvent::Connected), events.recv().await);
}

#[tokio::test]
async fn every_subscriber_receives_every_event() {
    let senders = ConnectionEventSenders::with_default_capacity();
    let mut first = senders.subscribe_events();
    let mut second = senders.subscribe_events();

    let producer = {
        let senders = senders.clone();
        tokio::spawn(async move {
            for index in 0..500 {
                senders.emit_net_msg_received(message(index)).await;
            }
        })
    };

    for expected in 0..500 {
        assert_eq!(expected, index_of(&first.recv().await.unwrap()));
        assert_eq!(expected, index_of(&second.recv().await.unwrap()));
    }
    producer.await.expect("the producer task panicked");
}

#[tokio::test]
async fn a_subscriber_only_sees_events_raised_after_it_subscribed() {
    let senders = ConnectionEventSenders::with_default_capacity();
    senders.emit_net_msg_received(message(1)).await;

    let mut events = senders.subscribe_events();
    senders.emit_net_msg_received(message(2)).await;

    assert_eq!(2, index_of(&events.recv().await.unwrap()));
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn dropped_subscribers_are_forgotten() {
    let senders = ConnectionEventSenders::with_default_capacity();
    let first = senders.subscribe_events();
    let mut second = senders.subscribe_events();
    assert_eq!(2, senders.event_subscriber_count());

    drop(first);
    senders.emit_connected().await;
    assert_eq!(1, senders.event_subscriber_count());
    assert_eq!(Some(ConnectionEvent::Connected), second.recv().await);

    drop(second);
    senders.emit_connected().await;
    assert_eq!(0, senders.event_subscriber_count());
}

#[tokio::test]
async fn emitting_without_subscribers_does_nothing() {
    let senders = ConnectionEventSenders::default();
    senders.emit_connected().await;
    senders.emit_net_msg_received(message(1)).await;
    senders
        .emit_disconnected(DisconnectedEventArgs::new(false))
        .await;
    assert_eq!(0, senders.event_subscriber_count());
}

#[tokio::test]
async fn clones_share_the_same_subscribers() {
    let senders = ConnectionEventSenders::with_default_capacity();
    let clone = senders.clone();
    let mut events = senders.subscribe_events();

    clone.emit_net_msg_received(message(7)).await;

    assert_eq!(7, index_of(&events.recv().await.unwrap()));
}

/// Events raised from several tasks at once still arrive in one order that
/// every subscriber agrees on, and each task's own events keep their order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_emitters_produce_one_consistent_order() {
    const TASKS: u32 = 4;
    const PER_TASK: u32 = 2_000;

    let senders = ConnectionEventSenders::with_default_capacity();
    let mut first = senders.subscribe_events();
    let mut second = senders.subscribe_events();

    let barrier = Arc::new(tokio::sync::Barrier::new(TASKS as usize));
    let handles: Vec<_> = (0..TASKS)
        .map(|task| {
            let senders = senders.clone();
            let barrier = barrier.clone();
            tokio::spawn(async move {
                barrier.wait().await;
                for sequence in 0..PER_TASK {
                    senders
                        .emit_net_msg_received(message(task << 24 | sequence))
                        .await;
                }
            })
        })
        .collect();

    let mut next_sequence = [0u32; TASKS as usize];
    for _ in 0..TASKS * PER_TASK {
        let a = index_of(&first.recv().await.unwrap());
        let b = index_of(&second.recv().await.unwrap());
        assert_eq!(a, b, "two subscribers saw different orders");

        let task = (a >> 24) as usize;
        let sequence = a & 0x00FF_FFFF;
        assert_eq!(
            next_sequence[task], sequence,
            "a task's events were reordered"
        );
        next_sequence[task] += 1;
    }

    for handle in handles {
        handle.await.expect("an emitter task panicked");
    }

    assert!(
        tokio::time::timeout(Duration::from_millis(20), first.recv())
            .await
            .is_err()
    );
}
