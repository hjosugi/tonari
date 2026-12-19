//! Optional, session-local XOR parity for short bursts of RTP from one frame.
//! Feed both message types through the same video sealer, each with its own
//! datagram counter. All fields below are inside the authenticated payload.
//!
//! Data:   media sequence (u32, starts at 1) | RTP
//! Parity: zero (u32) | last media sequence (u32) | count (u8) | XOR of
//!         lengths (u16) | XOR of RTP packets, right padded with zeros.
//! Integers are big endian. Parity loss never opens a gap in media numbering.
use anyhow::{Result, ensure};

const GROUP: u8 = 16;
const HEADER: usize = 11;
pub const MTU: u32 = crate::media::RTP_MTU - HEADER as u32;

fn xor(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d ^= s;
    }
}

fn valid(packet: &[u8]) -> bool {
    (12..=MTU as usize).contains(&packet.len()) && packet[0] >> 6 == 2
}

#[derive(Default)]
pub struct Encoder {
    seq: u32,
    timestamp: [u8; 4],
    count: u8,
    lengths: u16,
    parity: Vec<u8>,
}

impl Encoder {
    pub fn encode(&mut self, rtp: &[u8]) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
        ensure!(valid(rtp), "invalid RTP size or version");
        self.seq = self
            .seq
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("media sequence exhausted"))?;
        let data = [&self.seq.to_be_bytes()[..], rtp].concat();

        // The marker closes an access unit. Also reset on timestamp changes
        // when a frame ended while the route was paused.
        if self.count == 0 || self.timestamp != rtp[4..8] {
            self.timestamp.copy_from_slice(&rtp[4..8]);
            self.count = 0;
            self.lengths = 0;
            self.parity.clear();
        }
        self.count += 1;
        self.lengths ^= rtp.len() as u16;
        self.parity
            .resize(self.parity.len().max(HEADER + rtp.len()), 0);
        xor(&mut self.parity[HEADER..], rtp);
        if self.count < GROUP && rtp[1] & 0x80 == 0 {
            return Ok((data, None));
        }
        let count = std::mem::take(&mut self.count);
        // Avoid doubling traffic for a solitary packet.
        if count == 1 {
            return Ok((data, None));
        }
        self.parity[4..8].copy_from_slice(&self.seq.to_be_bytes());
        self.parity[8] = count;
        self.parity[9..11].copy_from_slice(&self.lengths.to_be_bytes());
        Ok((data, Some(std::mem::take(&mut self.parity))))
    }
}

// Keep at most the replay window for the connection, regardless of the
// sequence numbers or group sizes supplied by the peer.
pub struct Decoder {
    recent: [Option<(u32, Vec<u8>)>; 128],
}

impl Default for Decoder {
    fn default() -> Self {
        Self {
            recent: std::array::from_fn(|_| None),
        }
    }
}

impl Decoder {
    // Called only after authentication. The bool marks a parity recovery.
    pub fn decode(
        &mut self,
        payload: &[u8],
        counter: u32,
        delivered: u32,
    ) -> Option<(u32, Vec<u8>, bool)> {
        let seq = u32::from_be_bytes(payload.get(..4)?.try_into().ok()?);
        let is_parity = seq == 0;
        let (seq, rtp) = if is_parity {
            self.recover(payload, counter, delivered)?
        } else {
            if seq > counter || seq <= delivered || !valid(&payload[4..]) {
                return None;
            }
            (seq, payload[4..].to_vec())
        };
        let slot = &mut self.recent[seq as usize % self.recent.len()];
        if slot.as_ref().is_some_and(|(n, _)| *n >= seq) {
            return None;
        }
        *slot = Some((seq, rtp.clone()));
        Some((seq, rtp, is_parity))
    }

    fn recover(&self, payload: &[u8], counter: u32, delivered: u32) -> Option<(u32, Vec<u8>)> {
        let (header, parity) = payload.split_at_checked(HEADER)?;
        let end = u32::from_be_bytes(header[4..8].try_into().ok()?);
        let count = header[8];
        if !(2..=GROUP).contains(&count) || end >= counter || end <= delivered {
            return None;
        }
        let first = end.checked_sub(u32::from(count))? + 1;
        let mut lost = None;
        let mut len = u16::from_be_bytes([header[9], header[10]]);
        let mut data = parity.to_vec();
        for n in first..=end {
            match &self.recent[n as usize % self.recent.len()] {
                Some((seq, rtp)) if *seq == n => {
                    if rtp.len() > data.len() {
                        return None;
                    }
                    len ^= rtp.len() as u16;
                    xor(&mut data, rtp);
                }
                _ if n > delivered && lost.is_none() => lost = Some(n),
                _ => return None,
            }
        }
        let lost = lost?;
        if usize::from(len) > data.len() {
            return None;
        }
        data.truncate(usize::from(len));
        valid(&data).then_some((lost, data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(timestamp: u8, marker: bool, len: usize) -> Vec<u8> {
        let mut data = vec![timestamp; len];
        data[0] = 0x80;
        data[1] = 96 | if marker { 0x80 } else { 0 };
        data
    }

    #[test]
    fn every_loss_position_and_length_including_marker() {
        for count in 2..=GROUP {
            let mut tx = Encoder::default();
            let mut data = vec![];
            let mut originals = vec![];
            let mut check = None;
            for n in 1..=count {
                let len = if n == 1 {
                    MTU as usize
                } else {
                    12 + n as usize
                };
                let rtp = packet(8, n == count, len);
                let (input, parity) = tx.encode(&rtp).unwrap();
                assert!(input.len() <= 1200);
                assert_eq!(parity.is_some(), n == count);
                check = parity;
                originals.push(rtp);
                data.push(input);
            }
            let parity = check.unwrap();
            assert_eq!(parity.len(), 1200);
            for lost in 0..data.len() {
                let mut rx = Decoder::default();
                for (i, input) in data.iter().enumerate().rev() {
                    if i != lost {
                        assert_eq!(rx.decode(input, i as u32 + 1, 0).unwrap().1, originals[i]);
                    }
                }
                let recovered = rx.decode(&parity, count as u32 + 1, lost as u32).unwrap();
                assert_eq!(recovered, (lost as u32 + 1, originals[lost].clone(), true));
                assert!(rx.decode(&data[lost], lost as u32 + 1, 0).is_none());
            }
        }
    }

    #[test]
    fn respect_timestamp_cap_and_invalid_input() {
        let mut tx = Encoder::default();
        assert!(tx.encode(&[]).is_err());
        assert!(tx.encode(&packet(0, false, MTU as usize + 1)).is_err());
        assert!(tx.encode(&packet(1, false, 50)).unwrap().1.is_none());
        assert!(tx.encode(&packet(2, true, 50)).unwrap().1.is_none());
        let mut rx = Decoder::default();
        for n in 1..=GROUP {
            let (_, parity) = tx.encode(&packet(3, false, 50)).unwrap();
            if n == GROUP {
                let mut p = parity.unwrap();
                assert_eq!(p[8], GROUP);
                assert!(rx.decode(&p, 19, 2).is_none()); // multiple losses
                for size in 0..HEADER {
                    assert!(rx.decode(&p[..size], 19, 2).is_none());
                }
                p[8] = 255;
                assert!(rx.decode(&p, 19, 2).is_none());
            } else {
                assert!(parity.is_none());
            }
        }
    }
}
