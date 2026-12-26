//! Recover small gaps without buffering an in-order video stream.
//! Media sequence starts at one per connection. It is the authenticated
//! datagram counter on legacy streams. FEC streams carry it inside the
//! sealed payload so a lost parity packet never triggers retransmission.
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
    last_media: u32,
    packets: VecDeque<(Instant, Vec<u8>)>,
    last_request: Option<Instant>,
}

impl Cache {
    pub fn insert(&mut self, packet: Vec<u8>, now: Instant) {
        // Exactly one insert per sealed media packet, including failed UDP
        // sends. The sealer rejects counter overflow before insertion.
        self.last_media += 1;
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
        for (offset, (at, packet)) in self.packets.iter_mut().rev().enumerate() {
            if now.duration_since(*at) > MAX_AGE {
                break;
            }
            if packet.is_empty() {
                continue;
            }
            let seq = self.last_media - offset as u32;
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
    // Probe only. Count arrivals here to include parity and read-ahead.
    loss: Option<SimulatedLoss>,
    video: Opener,
    fec: Option<Box<crate::fec::Decoder>>,
    last: u32,
    repair: bool,
    last_request: Option<Instant>,
}

struct SimulatedLoss {
    every: u64,
    received: u64,
}

impl Stream {
    pub fn new(video: Opener, repair: bool, fec: bool) -> Self {
        Self {
            loss: None,
            video,
            fec: fec.then(Box::default),
            last: 0,
            repair,
            last_request: None,
        }
    }

    pub fn supports_repair(&self) -> bool {
        self.repair
    }

    pub fn simulate_loss(&mut self, every: u32) {
        self.loss = Some(SimulatedLoss {
            every: u64::from(every),
            received: 0,
        });
    }

    pub fn simulated_drops(&self) -> Option<u64> {
        self.loss.as_ref().map(|loss| loss.received / loss.every)
    }

    fn authenticate(&mut self, wire: &[u8]) -> Option<(u32, Vec<u8>, bool)> {
        if let Some(loss) = &mut self.loss {
            loss.received += 1;
            if loss.received.is_multiple_of(loss.every) {
                return None;
            }
        }
        let packet = self.video.open(wire)?;
        let seq = sequence(wire);
        if let Some(fec) = &mut self.fec {
            return fec.decode(&packet, seq, self.last);
        }
        // A missing packet can arrive after we've abandoned its frame.
        // Letting it through would create another decoder discontinuity.
        (seq > self.last).then_some((seq, packet, false))
    }

    /// udpsrc is synchronously inside its source pad probe here. Only this
    /// streaming thread reads the socket. The main loop remains free for input.
    pub fn receive(
        &mut self,
        wire: &[u8],
        udp: &UdpSocket,
        request: impl FnOnce(u32, u8) -> bool,
    ) -> Option<Batch> {
        self.receive_with_clock(Instant::now, wire, udp, request)
    }

    fn receive_with_clock(
        &mut self,
        now: impl Fn() -> Instant,
        wire: &[u8],
        udp: &UdpSocket,
        request: impl FnOnce(u32, u8) -> bool,
    ) -> Option<Batch> {
        let (seq, packet, parity) = self.authenticate(wire)?;
        let mut fec_recovered = u32::from(parity);
        let first = self.last + 1;
        let gap = seq - first;
        if gap == 0 || gap > u32::from(MAX_GAP) {
            self.last = seq;
            return Some(Batch {
                earlier: Vec::new(),
                packet,
                recovered: fec_recovered,
                fec_recovered,
                missed: gap,
            });
        }

        let start = now();
        let mut request = (self.repair
            && self
                .last_request
                .is_none_or(|t| start.duration_since(t) >= COOLDOWN))
        .then_some(request);
        // Allow already queued packets to close a small reorder without a
        // control round trip. The entire repair still has a single deadline.
        let mut deadline = start
            + if request.is_some() && (self.fec.is_none() || gap > 1) {
                Duration::from_micros(500)
            } else {
                REORDER_WAIT
            };
        let mut packets = vec![(seq, packet)];
        let mut missing = gap;
        let mut recovered = fec_recovered;
        let mut buf = [0; 1233]; // One extra byte rejects oversized, truncated UDP.
        // Bound both the work and the wait. Never restart the timer on arrival.
        for _ in 1..WINDOW {
            let remaining = deadline.saturating_duration_since(now());
            let mut fds = [PollFd::new(udp, PollFlags::IN)];
            if remaining.is_zero()
                || !matches!(poll(&mut fds, Some(&remaining.try_into().unwrap())), Ok(1))
            {
                let Some(send) = request.take() else { break };
                if now().duration_since(start) >= REPAIR_WAIT || !send(first, gap as u8) {
                    break;
                }
                self.last_request = Some(start);
                deadline = start + REPAIR_WAIT;
                continue;
            }
            let Ok(len) = udp.recv(&mut buf) else { break };
            let Some((n, data, parity)) = self.authenticate(&buf[..len]) else {
                continue;
            };
            // A reordered original can follow reconstruction in this batch.
            if self.fec.is_some() && packets.iter().any(|(seen, _)| *seen == n) {
                continue;
            }
            packets.push((n, data));
            fec_recovered += u32::from(parity);
            recovered += u32::from(n < seq || parity);
            if n < seq {
                missing -= 1;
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
            recovered,
            fec_recovered,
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
    pub fec_recovered: u32,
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
        let mut stream = Stream::new(rx, true, false);
        let mut cache = Cache::default();
        let socket = socket();
        let dest = socket.local_addr().unwrap();
        let packets: Vec<_> = (1..=MAX_GAP + 1).map(|i| tx.seal(&[i]).unwrap()).collect();
        // The test sends synchronously on loopback. Keep scheduler pauses
        // out of the packet age and repair deadlines.
        let now = Instant::now();
        for p in &packets {
            cache.insert(p.clone(), now);
        }
        let last = packets.last().unwrap();
        let batch = stream
            .receive_with_clock(
                || now,
                last,
                &socket,
                |first, count| {
                    assert_eq!((first, count), (1, MAX_GAP));
                    cache.resend(first, count, now, |packet| {
                        socket.send_to(packet, dest).unwrap();
                    });
                    true
                },
            )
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
    fn repair_deadline_includes_time_spent_requesting_packets() {
        let (mut tx, rx) = test_video_pair();
        let mut stream = Stream::new(rx, true, false);
        let udp = socket();
        let first = tx.seal(&[1]).unwrap();
        let second = tx.seal(&[2]).unwrap();
        let start = Instant::now();
        let now = std::cell::Cell::new(start);
        let batch = stream
            .receive_with_clock(
                || now.get(),
                &second,
                &udp,
                |seq, count| {
                    assert_eq!((seq, count), (1, 1));
                    udp.send_to(&first, udp.local_addr().unwrap()).unwrap();
                    now.set(start + REPAIR_WAIT);
                    true
                },
            )
            .unwrap();
        assert_eq!(now.get(), start + REPAIR_WAIT);
        assert_eq!((batch.missed, batch.recovered), (1, 0));
        assert_eq!(batch.packet, [2]);
    }

    #[test]
    fn reorder_works_with_a_legacy_host_and_ignores_bad_data() {
        let (mut tx, rx) = test_video_pair();
        let mut stream = Stream::new(rx, false, false);
        let socket = socket();
        let dest = socket.local_addr().unwrap();
        let first = tx.seal(&[1]).unwrap();
        let next = tx.seal(&[2]).unwrap();
        let mut bad = first.clone();
        bad[16] ^= 1;
        socket.send_to(&bad, dest).unwrap();
        socket.send_to(&first, dest).unwrap();
        let now = Instant::now();
        let batch = stream
            .receive_with_clock(|| now, &next, &socket, |_, _| unreachable!())
            .unwrap();
        assert_eq!(batch.earlier, vec![vec![1]]);
        assert_eq!(batch.packet, vec![2]);
        assert_eq!(batch.missed, 0);
    }

    #[test]
    fn expired_holes_do_not_reopen_and_invalid_packets_never_request_repair() {
        let (mut tx, rx) = test_video_pair();
        let mut stream = Stream::new(rx, true, false);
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

    fn protected_frame(
        tx: &mut crate::crypto::Sealer,
        enc: &mut crate::fec::Encoder,
    ) -> Vec<Vec<u8>> {
        let mut wires = vec![];
        for n in 1..=4 {
            let mut rtp = vec![0; 100 + n];
            rtp[0] = 0x80;
            rtp[1] = if n == 4 { 0xe0 } else { 0x60 };
            rtp[3] = n as u8;
            let (data, parity) = enc.encode(&rtp).unwrap();
            wires.push(tx.seal(&data).unwrap());
            if let Some(p) = parity {
                wires.push(tx.seal(&p).unwrap());
            }
        }
        wires
    }

    #[test]
    fn parity_restores_first_or_last_without_a_round_trip() {
        let (mut tx, rx) = test_video_pair();
        let mut stream = Stream::new(rx, true, true);
        let mut enc = crate::fec::Encoder::default();
        let udp = socket();
        let never = |_, _| panic!("unexpected repair");
        let packets = protected_frame(&mut tx, &mut enc);
        for p in &packets[2..] {
            udp.send_to(p, udp.local_addr().unwrap()).unwrap();
        }
        let now = Instant::now();
        let batch = stream
            .receive_with_clock(|| now, &packets[1], &udp, never)
            .unwrap();
        assert_eq!(
            (batch.recovered, batch.fec_recovered, batch.missed),
            (1, 1, 0)
        );
        assert_eq!(
            batch.earlier.iter().map(|p| p[3]).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(batch.packet[3], 4);
        assert!(stream.receive(&packets[0], &udp, never).is_none());
        let p = protected_frame(&mut tx, &mut enc);
        for wire in &p[..3] {
            assert_eq!(stream.receive(wire, &udp, never).unwrap().missed, 0);
        }
        let mut corrupt = p[4].clone();
        corrupt[18] ^= 1;
        assert!(stream.receive(&corrupt, &udp, never).is_none());
        let batch = stream.receive(&p[4], &udp, never).unwrap();
        assert_eq!(
            (batch.packet[3], batch.fec_recovered, batch.missed),
            (4, 1, 0)
        );
        assert!(stream.receive(&p[4], &udp, never).is_none());
    }

    #[test]
    fn lost_parity_does_not_shift_repair_requests() {
        let (mut tx, rx) = test_video_pair();
        let mut stream = Stream::new(rx, true, true);
        let mut enc = crate::fec::Encoder::default();
        let udp = socket();
        let mut cache = Cache::default();
        let first = protected_frame(&mut tx, &mut enc);
        let now = Instant::now();
        for p in &first[..4] {
            cache.insert(p.clone(), now);
            assert_eq!(
                stream
                    .receive(p, &udp, |_, _| unreachable!())
                    .unwrap()
                    .missed,
                0
            );
        }
        let second = protected_frame(&mut tx, &mut enc);
        for p in &second[..4] {
            cache.insert(p.clone(), now);
        }
        assert_eq!(
            stream
                .receive(&second[0], &udp, |_, _| unreachable!())
                .unwrap()
                .missed,
            0
        );
        udp.send_to(&second[4], udp.local_addr().unwrap()).unwrap();
        let batch = stream
            .receive_with_clock(
                || now,
                &second[3],
                &udp,
                |first, count| {
                    assert_eq!((first, count), (6, 2));
                    cache.resend(first, count, now, |p| {
                        udp.send_to(p, udp.local_addr().unwrap()).unwrap();
                    });
                    true
                },
            )
            .unwrap();
        assert_eq!(
            (batch.recovered, batch.fec_recovered, batch.missed),
            (2, 0, 0)
        );
        assert_eq!(
            batch.earlier.iter().map(|p| p[3]).collect::<Vec<_>>(),
            [2, 3]
        );
    }
}
