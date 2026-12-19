//! Recover small gaps without buffering an in-order video stream.
//! The sequence number is the authenticated datagram counter, not the
//! wrapping RTP sequence. It starts at 1 and belongs to one video key.
use std::collections::VecDeque;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, poll};

use crate::crypto::Opener;

const MAX_GAP: u8 = 16;
const WINDOW: usize = 128; // Opener's replay window
const COOLDOWN: Duration = Duration::from_millis(25);
const MAX_AGE: Duration = Duration::from_millis(150);
const REORDER_WAIT: Duration = Duration::from_millis(3);
const REPAIR_WAIT: Duration = Duration::from_millis(16);

fn sequence(wire: &[u8]) -> u32 {
    // Called only after successful seal or open.
    u32::from_be_bytes(wire[..4].try_into().unwrap())
}

#[derive(Default)]
pub struct Cache {
    packets: VecDeque<(Instant, Vec<u8>)>,
    last_request: Option<Instant>,
}

impl Cache {
    pub fn insert(&mut self, packet: Vec<u8>, now: Instant) {
        if self.packets.len() == WINDOW {
            self.packets.pop_front();
        }
        self.packets.push_back((now, packet));
    }

    pub fn resend(&mut self, first: u32, count: u8, now: Instant, mut send: impl FnMut(&[u8])) {
        if first == 0
            || !(1..=MAX_GAP).contains(&count)
            || self
                .last_request
                .is_some_and(|t| now.duration_since(t) < COOLDOWN)
        {
            return;
        }
        self.last_request = Some(now);
        // Never re-encrypt a packet or send a second copy twice. Keep empty
        // slots in the queue so that it still tracks the last WINDOW sends.
        for (at, packet) in self.packets.iter_mut().rev() {
            if now.duration_since(*at) > MAX_AGE {
                break;
            }
            if packet.is_empty() {
                continue;
            }
            let seq = sequence(packet);
            if seq < first {
                break;
            }
            if seq - first < u32::from(count) {
                send(packet);
                packet.clear();
            }
        }
    }
}

pub struct Stream {
    video: Opener,
    last: u32,
    repair: bool,
    last_request: Option<Instant>,
}

impl Stream {
    pub fn new(video: Opener, repair: bool) -> Self {
        Self {
            video,
            last: 0,
            repair,
            last_request: None,
        }
    }

    fn authenticate(&mut self, wire: &[u8]) -> Option<(u32, Vec<u8>)> {
        let packet = self.video.open(wire)?;
        let seq = sequence(wire);
        // A missing packet can arrive after we've abandoned its frame.
        // Letting it through would create another decoder discontinuity.
        (seq > self.last).then_some((seq, packet))
    }

    /// udpsrc is synchronously inside its source pad probe here. Only this
    /// streaming thread reads the socket. The main loop remains free for input.
    pub fn receive(
        &mut self,
        wire: &[u8],
        udp: &UdpSocket,
        request: impl FnOnce(u32, u8) -> bool,
    ) -> Option<Batch> {
        let (seq, packet) = self.authenticate(wire)?;
        let first = self.last + 1;
        let gap = seq - first;
        if gap == 0 || gap > u32::from(MAX_GAP) {
            self.last = seq;
            return Some(Batch {
                earlier: Vec::new(),
                packet,
                recovered: 0,
                missed: gap,
            });
        }

        let start = Instant::now();
        let mut request = (self.repair
            && self
                .last_request
                .is_none_or(|t| start.duration_since(t) >= COOLDOWN))
        .then_some(request);
        // Allow already queued packets to close a small reorder without a
        // control round trip. The entire repair still has a single deadline.
        let mut deadline = start
            + if request.is_some() {
                Duration::from_micros(500)
            } else {
                REORDER_WAIT
            };
        let mut packets = vec![(seq, packet)];
        let mut missing = gap;
        let mut buf = [0; 1233]; // One extra byte rejects oversized, truncated UDP.
        // Bound both the work and the wait. Never restart the timer on arrival.
        for _ in 1..WINDOW {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let mut fds = [PollFd::new(udp, PollFlags::IN)];
            if remaining.is_zero()
                || !matches!(poll(&mut fds, Some(&remaining.try_into().unwrap())), Ok(1))
            {
                let Some(send) = request.take() else { break };
                if start.elapsed() >= REPAIR_WAIT || !send(first, gap as u8) {
                    break;
                }
                self.last_request = Some(start);
                deadline = start + REPAIR_WAIT;
                continue;
            }
            let Ok(len) = udp.recv(&mut buf) else { break };
            let Some((n, data)) = self.authenticate(&buf[..len]) else {
                continue;
            };
            packets.push((n, data));
            if n < seq {
                missing -= 1; // Opener already rejected duplicates.
                if missing == 0 {
                    break;
                }
            }
            if n - first >= WINDOW as u32 - 1 {
                break;
            }
        }
        packets.sort_unstable_by_key(|(n, _)| *n);
        let (end, packet) = packets.pop().unwrap();
        self.last = end;
        Some(Batch {
            recovered: gap - missing,
            missed: end - first - packets.len() as u32,
            earlier: packets.into_iter().map(|(_, bytes)| bytes).collect(),
            packet,
        })
    }
}

pub struct Batch {
    pub earlier: Vec<Vec<u8>>,
    pub packet: Vec<u8>,
    pub recovered: u32,
    pub missed: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::test_video_pair;

    fn socket() -> UdpSocket {
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.set_nonblocking(true).unwrap();
        udp
    }

    #[test]
    fn restore_a_burst_and_reject_late_duplicates() {
        let (mut tx, rx) = test_video_pair();
        let mut stream = Stream::new(rx, true);
        let mut cache = Cache::default();
        let socket = socket();
        let dest = socket.local_addr().unwrap();
        let packets: Vec<_> = (1..=MAX_GAP + 1).map(|i| tx.seal(&[i]).unwrap()).collect();
        for p in &packets {
            cache.insert(p.clone(), Instant::now());
        }
        let last = packets.last().unwrap();
        let batch = stream
            .receive(last, &socket, |first, count| {
                assert_eq!((first, count), (1, MAX_GAP));
                cache.resend(first, count, Instant::now(), |packet| {
                    socket.send_to(packet, dest).unwrap();
                });
                true
            })
            .unwrap();
        assert_eq!(batch.missed, 0);
        assert_eq!(batch.recovered, MAX_GAP as u32);
        assert_eq!(
            batch.earlier,
            (1..=MAX_GAP).map(|i| vec![i]).collect::<Vec<_>>()
        );
        assert_eq!(batch.packet, vec![MAX_GAP + 1]);
        assert!(
            stream
                .receive(&packets[1], &socket, |_, _| unreachable!())
                .is_none()
        );
    }

    #[test]
    fn reorder_works_with_a_legacy_host_and_ignores_bad_data() {
        let (mut tx, rx) = test_video_pair();
        let mut stream = Stream::new(rx, false);
        let socket = socket();
        let dest = socket.local_addr().unwrap();
        let first = tx.seal(&[1]).unwrap();
        let next = tx.seal(&[2]).unwrap();
        let mut bad = first.clone();
        bad[16] ^= 1;
        socket.send_to(&bad, dest).unwrap();
        socket.send_to(&first, dest).unwrap();
        let batch = stream
            .receive(&next, &socket, |_, _| unreachable!())
            .unwrap();
        assert_eq!(batch.earlier, vec![vec![1]]);
        assert_eq!(batch.packet, vec![2]);
        assert_eq!(batch.missed, 0);
    }

    #[test]
    fn expired_holes_do_not_reopen_and_invalid_packets_never_request_repair() {
        let (mut tx, rx) = test_video_pair();
        let mut stream = Stream::new(rx, true);
        let udp = socket();
        let late = tx.seal(&[0]).unwrap();
        let next = tx.seal(&[1]).unwrap();
        let mut bad = next.clone();
        bad[16] ^= 1;
        let never = |_, _| unreachable!();
        assert!(stream.receive(&bad, &udp, never).is_none());
        let batch = stream.receive(&next, &udp, |_, _| false).unwrap();
        assert_eq!(batch.missed, 1);
        assert!(stream.receive(&late, &udp, never).is_none());
        for _ in 0..=MAX_GAP {
            tx.seal(&[]).unwrap();
        }
        let batch = stream
            .receive(&tx.seal(&[2]).unwrap(), &udp, never)
            .unwrap();
        assert_eq!(batch.missed, u32::from(MAX_GAP) + 1);
    }

    #[test]
    fn cache_bounds_rate_age_size_and_repeat_sends() {
        let mut cache = Cache::default();
        let now = Instant::now();
        for seq in 1..=WINDOW as u32 + 1 {
            cache.insert(seq.to_be_bytes().to_vec(), now);
        }
        assert_eq!(cache.packets.len(), WINDOW);
        let never = |_: &[u8]| unreachable!();
        cache.resend(0, 1, now, never);
        cache.resend(2, MAX_GAP + 1, now, never);
        cache.resend(1, 1, now, never);
        cache.resend(2, 1, now, never);
        let mut sent = 0;
        cache.resend(2, 1, now + COOLDOWN, |_| sent += 1);
        assert_eq!(sent, 1);
        cache.resend(2, 1, now + 2 * COOLDOWN, never);
        cache.resend(3, 1, now + MAX_AGE + COOLDOWN, never);
    }
}
