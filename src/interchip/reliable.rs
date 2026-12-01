use super::frame::LinkFrame;
use heapless::Deque;

pub const LINK_TX_WINDOW: usize = 4;

/// Keeps application records aligned with the sender window so unacknowledged
/// records can be rebuilt after a link-session reset.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReliableDeliveryQueue<T> {
    inflight: Deque<T, LINK_TX_WINDOW>,
    retry: Deque<T, LINK_TX_WINDOW>,
}

impl<T> ReliableDeliveryQueue<T> {
    pub const fn new() -> Self {
        Self {
            inflight: Deque::new(),
            retry: Deque::new(),
        }
    }

    pub fn record_queued(&mut self, value: T) -> Result<(), T> {
        self.inflight.push_back(value)
    }

    pub fn acknowledge(&mut self, count: usize) {
        for _ in 0..count {
            let _ = self.inflight.pop_front();
        }
    }

    pub fn next_retry(&mut self) -> Option<T> {
        self.retry.pop_front()
    }

    pub fn retry_after_session_reset(&mut self) {
        while let Some(value) = self.inflight.pop_back() {
            // The combined retry + inflight population never exceeds the
            // transport window, so this can fail only if invariants drift.
            if let Err(value) = self.retry.push_front(value) {
                let _ = self.inflight.push_back(value);
                return;
            }
        }
    }

    pub fn has_inflight(&self) -> bool {
        !self.inflight.is_empty()
    }
}

impl<T> Default for ReliableDeliveryQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PendingFrame {
    frame: LinkFrame,
    last_sent_ms: u64,
    attempts: u8,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReliableSender {
    session_id: u32,
    next_sequence: u16,
    pending: [Option<PendingFrame>; LINK_TX_WINDOW],
}

impl ReliableSender {
    pub const fn new(session_id: u32) -> Self {
        Self {
            session_id,
            next_sequence: 1,
            pending: [None; LINK_TX_WINDOW],
        }
    }

    pub const fn session_id(&self) -> u32 {
        self.session_id
    }

    pub fn pending_len(&self) -> usize {
        self.pending.iter().flatten().count()
    }

    pub fn reset_session(&mut self, session_id: u32) {
        self.session_id = session_id;
        self.next_sequence = 1;
        self.pending = [None; LINK_TX_WINDOW];
    }

    pub fn queue(
        &mut self,
        payload: &[u8],
        record_count: u8,
        now_ms: u64,
    ) -> Result<LinkFrame, SenderError> {
        let Some(slot) = self.pending.iter().position(Option::is_none) else {
            return Err(SenderError::WindowFull);
        };
        let mut frame = LinkFrame::empty(self.session_id);
        frame
            .set_payload(payload, record_count)
            .map_err(|_| SenderError::PayloadTooLong)?;
        frame.header.tx_sequence = self.next_sequence;
        self.next_sequence = next_sequence(self.next_sequence);
        self.pending[slot] = Some(PendingFrame {
            frame,
            last_sent_ms: now_ms,
            attempts: 1,
        });
        Ok(frame)
    }

    /// Queue an already encoded payload with this sender's session and sequence.
    pub fn queue_replay(
        &mut self,
        frame: &LinkFrame,
        now_ms: u64,
    ) -> Result<LinkFrame, SenderError> {
        self.queue(frame.payload(), frame.header.record_count, now_ms)
    }

    pub fn acknowledge(&mut self, cumulative_ack: u16) -> usize {
        let Some(index) = self.pending.iter().position(|pending| {
            pending.is_some_and(|pending| pending.frame.header.tx_sequence == cumulative_ack)
        }) else {
            return 0;
        };
        let removed = index + 1;
        for destination in 0..LINK_TX_WINDOW {
            self.pending[destination] = self.pending.get(destination + removed).copied().flatten();
        }
        removed
    }

    pub fn retransmit_at(&self, timeout_ms: u64) -> Option<u64> {
        self.pending
            .iter()
            .flatten()
            .next()
            .map(|pending| pending.last_sent_ms.saturating_add(timeout_ms))
    }

    pub fn poll_retransmit(
        &mut self,
        now_ms: u64,
        timeout_ms: u64,
        max_attempts: u8,
    ) -> RetransmitAction {
        let Some(pending) = self.pending.iter_mut().flatten().next() else {
            return RetransmitAction::Idle;
        };
        if now_ms.saturating_sub(pending.last_sent_ms) < timeout_ms {
            return RetransmitAction::Idle;
        }
        if pending.attempts >= max_attempts {
            return RetransmitAction::LinkResetRequired;
        }
        pending.attempts = pending.attempts.saturating_add(1);
        pending.last_sent_ms = now_ms;
        RetransmitAction::Send(pending.frame)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SenderError {
    PayloadTooLong,
    WindowFull,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RetransmitAction {
    Idle,
    Send(LinkFrame),
    LinkResetRequired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReliableReceiver {
    session_id: Option<u32>,
    cumulative_ack: u16,
}

impl ReliableReceiver {
    pub const fn new() -> Self {
        Self {
            session_id: None,
            cumulative_ack: 0,
        }
    }

    pub const fn cumulative_ack(self) -> u16 {
        self.cumulative_ack
    }

    pub const fn session_id(self) -> Option<u32> {
        self.session_id
    }

    pub fn reset_session(&mut self, session_id: u32) {
        self.session_id = Some(session_id);
        self.cumulative_ack = 0;
    }

    pub fn receive(&mut self, frame: &LinkFrame) -> ReceiveDisposition {
        let session_changed = self.session_id != Some(frame.header.session_id);
        if session_changed {
            self.session_id = Some(frame.header.session_id);
            self.cumulative_ack = 0;
        }
        if frame.header.tx_sequence == 0 {
            return if session_changed {
                ReceiveDisposition::SessionChanged
            } else {
                ReceiveDisposition::Empty
            };
        }
        let expected = next_sequence(self.cumulative_ack);
        if frame.header.tx_sequence == expected {
            self.cumulative_ack = frame.header.tx_sequence;
            ReceiveDisposition::Accepted {
                session_changed,
                cumulative_ack: self.cumulative_ack,
            }
        } else if is_recent_sequence(frame.header.tx_sequence, self.cumulative_ack) {
            ReceiveDisposition::Duplicate {
                cumulative_ack: self.cumulative_ack,
            }
        } else {
            ReceiveDisposition::Gap {
                expected,
                cumulative_ack: self.cumulative_ack,
            }
        }
    }
}

impl Default for ReliableReceiver {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReceiveDisposition {
    Empty,
    SessionChanged,
    Accepted {
        session_changed: bool,
        cumulative_ack: u16,
    },
    Duplicate {
        cumulative_ack: u16,
    },
    Gap {
        expected: u16,
        cumulative_ack: u16,
    },
}

const fn next_sequence(sequence: u16) -> u16 {
    if sequence == u16::MAX || sequence == 0 {
        1
    } else {
        sequence + 1
    }
}

const fn previous_sequence(sequence: u16) -> u16 {
    if sequence <= 1 {
        u16::MAX
    } else {
        sequence - 1
    }
}

fn is_recent_sequence(candidate: u16, cumulative_ack: u16) -> bool {
    let mut recent = cumulative_ack;
    for _ in 0..LINK_TX_WINDOW {
        if candidate == recent {
            return true;
        }
        recent = previous_sequence(recent);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_queue_replays_only_unacknowledged_values_in_order() {
        let mut delivery = ReliableDeliveryQueue::new();
        for value in 1..=4 {
            delivery.record_queued(value).unwrap();
        }
        delivery.acknowledge(2);
        delivery.retry_after_session_reset();

        assert_eq!(delivery.next_retry(), Some(3));
        delivery.record_queued(3).unwrap();
        assert_eq!(delivery.next_retry(), Some(4));
        delivery.record_queued(4).unwrap();
        delivery.acknowledge(2);
        assert!(!delivery.has_inflight());
        assert_eq!(delivery.next_retry(), None);
    }

    #[test]
    fn four_frame_window_and_cumulative_ack_release_prefix() {
        let mut sender = ReliableSender::new(7);
        for expected in 1..=4 {
            assert_eq!(
                sender
                    .queue(&[expected as u8], 1, 0)
                    .unwrap()
                    .header
                    .tx_sequence,
                expected
            );
        }
        assert_eq!(sender.queue(&[5], 1, 0), Err(SenderError::WindowFull));
        assert_eq!(sender.acknowledge(2), 2);
        assert_eq!(sender.pending_len(), 2);
        assert_eq!(sender.queue(&[5], 1, 0).unwrap().header.tx_sequence, 5);
    }

    #[test]
    fn receiver_deduplicates_and_does_not_ack_across_gap() {
        let mut receiver = ReliableReceiver::new();
        let mut first = LinkFrame::empty(9);
        first.header.tx_sequence = 1;
        assert_eq!(
            receiver.receive(&first),
            ReceiveDisposition::Accepted {
                session_changed: true,
                cumulative_ack: 1
            }
        );
        assert_eq!(
            receiver.receive(&first),
            ReceiveDisposition::Duplicate { cumulative_ack: 1 }
        );
        let mut second = first;
        second.header.tx_sequence = 2;
        assert!(matches!(
            receiver.receive(&second),
            ReceiveDisposition::Accepted {
                cumulative_ack: 2,
                ..
            }
        ));
        assert_eq!(
            receiver.receive(&first),
            ReceiveDisposition::Duplicate { cumulative_ack: 2 }
        );
        let mut third = first;
        third.header.tx_sequence = 3;
        let mut fourth = first;
        fourth.header.tx_sequence = 4;
        assert_eq!(
            receiver.receive(&fourth),
            ReceiveDisposition::Gap {
                expected: 3,
                cumulative_ack: 2
            }
        );
        assert_eq!(receiver.cumulative_ack(), 2);
        assert_eq!(
            receiver.receive(&third),
            ReceiveDisposition::Accepted {
                session_changed: false,
                cumulative_ack: 3
            }
        );
    }

    #[test]
    fn retries_eventually_require_link_reset_without_double_delivery() {
        let mut sender = ReliableSender::new(1);
        let original = sender.queue(&[1, 2], 1, 10).unwrap();
        assert_eq!(sender.poll_retransmit(19, 10, 2), RetransmitAction::Idle);
        assert_eq!(
            sender.poll_retransmit(20, 10, 2),
            RetransmitAction::Send(original)
        );
        assert_eq!(
            sender.poll_retransmit(30, 10, 2),
            RetransmitAction::LinkResetRequired
        );
    }

    #[test]
    fn session_change_discards_receive_history() {
        let mut receiver = ReliableReceiver::new();
        let mut old = LinkFrame::empty(1);
        old.header.tx_sequence = 1;
        receiver.receive(&old);
        let mut new = LinkFrame::empty(2);
        new.header.tx_sequence = 1;
        assert_eq!(
            receiver.receive(&new),
            ReceiveDisposition::Accepted {
                session_changed: true,
                cumulative_ack: 1
            }
        );
    }

    #[test]
    fn sender_session_change_discards_every_pending_frame() {
        let mut sender = ReliableSender::new(1);
        sender.queue(&[1], 1, 0).unwrap();
        sender.queue(&[2], 1, 0).unwrap();
        sender.reset_session(9);
        assert_eq!(sender.session_id(), 9);
        assert_eq!(sender.pending_len(), 0);
        assert_eq!(sender.queue(&[3], 1, 0).unwrap().header.tx_sequence, 1);
    }

    #[test]
    fn sequence_wrap_skips_reserved_zero() {
        let mut receiver = ReliableReceiver {
            session_id: Some(1),
            cumulative_ack: u16::MAX,
        };
        let mut wrapped = LinkFrame::empty(1);
        wrapped.header.tx_sequence = 1;
        assert_eq!(
            receiver.receive(&wrapped),
            ReceiveDisposition::Accepted {
                session_changed: false,
                cumulative_ack: 1
            }
        );
    }

    #[test]
    fn sender_sequence_wrap_skips_reserved_zero() {
        let mut sender = ReliableSender::new(1);
        sender.next_sequence = u16::MAX;
        assert_eq!(
            sender.queue(&[1], 1, 0).unwrap().header.tx_sequence,
            u16::MAX
        );
        assert_eq!(sender.queue(&[2], 1, 0).unwrap().header.tx_sequence, 1);
    }

    #[test]
    fn pipelined_delivery_remains_acknowledgeable_across_sequence_wrap() {
        let mut sender = ReliableSender::new(1);
        let mut receiver = ReliableReceiver::new();
        let mut delivered = 0u32;

        while delivered < 70_000 {
            let mut queued = heapless::Vec::<LinkFrame, LINK_TX_WINDOW>::new();
            while sender.pending_len() < LINK_TX_WINDOW
                && delivered + (queued.len() as u32) < 70_000
            {
                queued
                    .push(sender.queue(&[0x5a], 1, u64::from(delivered)).unwrap())
                    .unwrap();
            }

            for frame in queued {
                assert!(matches!(
                    receiver.receive(&frame),
                    ReceiveDisposition::Accepted { .. }
                ));
            }
            let acknowledged = sender.acknowledge(receiver.cumulative_ack());
            delivered += acknowledged as u32;
            assert!(acknowledged > 0);
        }

        assert_eq!(delivered, 70_000);
        assert_eq!(sender.pending_len(), 0);
    }
}
#[test]
fn replay_reuses_payload_with_fresh_session_and_sequence() {
    let mut sender = ReliableSender::new(7);
    let mut delivery = ReliableDeliveryQueue::new();
    sender.queue(&[0xaa], 1, 0).unwrap(); // Unjournaled hello.
    for payload in [&[1, 2][..], &[3, 4, 5][..]] {
        let mut frame = sender.queue(payload, 1, 0).unwrap();
        frame.set_ack(Some(20), 14);
        delivery.record_queued(frame).unwrap();
    }
    delivery.retry_after_session_reset();
    sender.reset_session(8);
    for (sequence, expected) in [(1, &[1, 2][..]), (2, &[3, 4, 5][..])] {
        let original = delivery.next_retry().unwrap();
        let replay = sender.queue_replay(&original, 100).unwrap();
        assert_eq!(replay.payload(), expected);
        assert_eq!(replay.header.record_count, original.header.record_count);
        assert_eq!(replay.header.session_id, 8);
        assert_eq!(replay.header.tx_sequence, sequence);
        assert_eq!(replay.header.ack_session, 0);
    }
}
