//! Port of cgminer's GekkoScience Compac A2 (BM1370) bring-up.
//!
//! This is a line-by-line translation of the working reference driver
//! (`cgminer/driver-gekko.c`, kanoi fork) rather than a reimplementation
//! from the datasheet. Every byte table below is copied verbatim from
//! that file; the comments name the cgminer symbol so the two can be
//! diffed.
//!
//! Why it exists: mujina's generic BM13xx bring-up does not reproduce
//! cgminer's ordering or its register writes, and one stick on this rig
//! (GS-10100073) hashes for cgminer but answers `found 0 chips` for
//! mujina. Porting the proven sequence byte-for-byte removes the
//! guesswork.
//!
//! Wire format (`compac_send2`, driver-gekko.c:442):
//!
//! ```text
//! 0x55 0xAA <payload...>   with bmcrc over payload[..len-1] ORed into
//!                          the last payload byte
//! ```
//!
//! The CRC is 5 bits wide and covers `8 * (len - 1)` bits of payload.

/// 5-bit CRC used by the BM13xx command frames.
///
/// Direct port of `bmcrc()` (driver-gekko.c:151); `bits` counts bits, not
/// bytes, and the caller passes `8 * len - 8`.
pub fn bmcrc(payload: &[u8], bits: usize) -> u8 {
    let mut c = [1u8; 5];
    let mut ptr_idx = 0usize;

    for i in 0..bits {
        let c1 = c[1];
        c[1] = c[0];
        c[0] = c[4] ^ u8::from(payload[ptr_idx] & (0x80 >> (i % 8)) != 0);
        c[4] = c[3];
        c[3] = c[2];
        c[2] = c1 ^ c[0];

        if (i + 1) % 8 == 0 {
            ptr_idx += 1;
        }
    }

    (c[4] << 4) | (c[3] << 3) | (c[2] << 2) | (c[1] << 1) | c[0]
}

/// Frames one payload the way `compac_send2` does.
pub fn encode(payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 2);
    frame.push(0x55);
    frame.push(0xAA);
    frame.extend_from_slice(payload);

    let bits = 8 * payload.len() - 8;
    let crc = bmcrc(payload, bits);
    *frame.last_mut().expect("frame is never empty") |= crc;
    frame
}

/// Chip address for chain position `i`, from `CHIPPY1397`
/// (driver-gekko.h:191): evenly spaced across the 0x00..0xFF range.
pub fn chip_address(chips: usize, i: usize) -> u8 {
    if chips == 0 {
        return 0;
    }
    (0x100 / chips) as u8 * i as u8
}

/// One write to the chain: the bytes to send and how long cgminer pauses
/// after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub name: &'static str,
    pub frame: Vec<u8>,
    pub delay_ms: u64,
}

fn step(name: &'static str, payload: &[u8], delay_ms: u64) -> Step {
    Step {
        name,
        frame: encode(payload),
        delay_ms,
    }
}

/// Ticket mask table, from `ticket_1397` (driver-gekko.c:1090).
///
/// `(diff, mask, cclimit)`: a row applies when the requested difficulty
/// is at least `diff` and the chain's core count is above `cclimit`.
const TICKETS: [(u32, u8, u32); 6] = [
    (32, 0xf8, 10_000),
    (16, 0xf0, 5_000),
    (8, 0xe0, 1_250),
    (4, 0xc0, 450),
    (2, 0x80, 150),
    (1, 0x00, 50),
];

/// Picks the ticket mask for a chain, following `set_ticket()`
/// (driver-gekko.c:1112). `diff` of 0.0 means "highest valid", which
/// cgminer implements as 128.
pub fn ticket_mask(diff: f32, cores: u32) -> u8 {
    let diff = if diff == 0.0 { 128.0 } else { diff };
    let wanted = diff.floor() as u32;

    for (row_diff, mask, cclimit) in TICKETS {
        if wanted >= row_diff && cores > cclimit {
            return mask;
        }
    }
    0
}

/// Frequency register bytes, from `calc_gsa1_freq()` (driver-gekko.c:1382).
///
/// cgminer expresses the PLL as `basef / (fb * (fc1+1) * (fc2+1))` with
/// `basef` rounded up to a multiple of `freq_mult` (25 MHz for this
/// board). The returned payload is the `freqbufall` template with those
/// fields filled in; the caller frames it with [`encode`].
pub fn frequency_payload(mhz: f32) -> [u8; 9] {
    const FREQ_MULT: f32 = 25.0;

    let f1 = mhz;
    let (fb, fc1, fc2) = if f1 >= 500.0 {
        (1.0, 4.0, 0.0)
    } else if f1 <= 150.0 {
        (2.0, 4.0, 2.0)
    } else if f1 <= 250.0 {
        (2.0, 4.0, 1.0)
    } else {
        (2.0, 4.0, 0.0)
    };

    let scale = f1 * fb * (fc1 + 1.0) * (fc2 + 1.0);
    let basef = FREQ_MULT * (scale / FREQ_MULT).ceil();
    let fa = basef / FREQ_MULT;

    let mut payload = [0x51, 0x09, 0x00, 0x08, 0x40, 0xf0, 0x02, 0x24, 0x00];
    payload[5] = fa as u8;
    payload[6] = fb as u8;
    payload[7] = (((fc1 as u8) & 0xf) << 4) + ((fc2 as u8) & 0xf);
    payload
}

/// The whole `compac_prepare()` BM1370 sequence (driver-gekko.c:1652).
///
/// Sent in order, each step after the previous step's delay. This is the
/// sequence cgminer uses on a chip it has just counted, and the one a
/// stick that "works in cgminer but not in mujina" is known to accept.
pub fn bring_up_steps(chips: usize, mhz: f32, mask: u8) -> Vec<Step> {
    let mut steps = Vec::new();

    // init1/init2: analog + misc control, then the chain is taken down.
    steps.push(step("init1", &[0x51, 0x09, 0x00, 0xa8, 0x00, 0x07, 0x00, 0x00, 0x00], 10));
    steps.push(step("init2", &[0x53, 0x05, 0x00, 0x18, 0xf0, 0x00, 0xc1, 0x00, 0x00], 100));
    steps.push(step("chainin", &[0x53, 0x05, 0x00, 0x00, 0x00], 100));

    // One broadcast per chip position; the first unaddressed chip takes
    // each address and forwards the rest.
    for i in 0..chips {
        let addr = chip_address(chips, i);
        steps.push(step("chippy", &[0x40, 0x05, 0x00, addr, 0x00], 10));
    }

    steps.push(step("init3", &[0x51, 0x09, 0x00, 0x3c, 0x80, 0x00, 0x8d, 0x04, 0x00], 10));
    steps.push(step("init4", &[0x51, 0x09, 0x00, 0x3c, 0x80, 0x00, 0x80, 0x0e, 0x00], 100));

    // set_ticket: broadcast, 20 ms because cgminer forces it.
    steps.push(step("ticket", &[0x51, 0x09, 0x00, 0x14, 0x00, 0x00, 0x00, mask, 0x00], 20));

    steps.push(step("init5", &[0x51, 0x09, 0x00, 0x58, 0x00, 0x01, 0x11, 0x11, 0x00], 50));
    steps.push(step("init6", &[0x52, 0x05, 0x00, 0x58, 0x00], 100));

    // Per-chip core enable, last chip in the string first. The address
    // lives at payload index 2 in every one of these templates, so it has
    // to be set before the frame is encoded: the CRC covers it.
    for i in (0..chips).rev() {
        let addr = chip_address(chips, i);
        let mut core0 = [0x41, 0x09, 0x00, 0x58, 0x00, 0x01, 0xf1, 0x11, 0x00];
        core0[2] = addr;
        steps.push(step("core0", &core0, 10));
        steps.push(step("core1", &[0x42, 0x05, 0x00, addr, 0x00], 10));
    }

    // calc_gsa1_freq: PLL pre-write, then the target frequency.
    steps.push(step("prefreq", &[0x51, 0x09, 0x00, 0x70, 0x0f, 0x0f, 0x0f, 0x00, 0x00], 10));
    let freq = frequency_payload(mhz);
    steps.push(step("freq", &freq, 20));

    steps.push(step("pll", &[0x51, 0x09, 0x00, 0x68, 0x5a, 0xa5, 0x5a, 0xa5, 0x00], 10));
    steps.push(step("hcn", &[0x51, 0x09, 0x00, 0x10, 0x00, 0x00, 0x0f, 0x25, 0x00], 10));

    // Per-chip core2/core3, again last chip first.
    for i in (0..chips).rev() {
        let addr = chip_address(chips, i);
        let mut core2 = [0x41, 0x09, 0x00, 0x2c, 0x00, 0x13, 0x00, 0x07, 0x00];
        core2[2] = addr;
        steps.push(step("core2", &core2, 10));
        steps.push(step("core3", &[0x42, 0x05, 0x00, addr, 0x00], 10));
    }

    steps.push(step("init7", &[0x51, 0x09, 0x00, 0xa8, 0x00, 0x07, 0x01, 0xf0, 0x00], 10));
    steps.push(step("init8", &[0x51, 0x09, 0x00, 0x18, 0xf0, 0x00, 0xc1, 0x00, 0x00], 10));
    steps.push(step("init8", &[0x51, 0x09, 0x00, 0x18, 0xf0, 0x00, 0xc1, 0x00, 0x00], 10));
    steps.push(step("init9", &[0x52, 0x05, 0x00, 0x18, 0x00], 10));

    // Chain-inactive tail. `initd` writes register 0x54, which configures
    // the BM1370's internal die temperature sensor; without it the
    // telemetry controller reads the diode with the wrong bias. This is
    // the change GekkoScience ships as their patched driver-gekko.c
    // (kanoi/cgminer f693daec + 7d882abd).
    steps.push(step("inita", &[0x51, 0x09, 0x00, 0x3c, 0x80, 0x00, 0x8b, 0x00, 0x00], 10));
    steps.push(step("initb", &[0x51, 0x09, 0x00, 0x3c, 0x80, 0x00, 0x80, 0x0e, 0x00], 10));
    steps.push(step("initc", &[0x51, 0x09, 0x00, 0x3c, 0x80, 0x00, 0x82, 0xaa, 0x00], 10));
    steps.push(step("initd", &[0x51, 0x09, 0x00, 0x54, 0x00, 0x00, 0x00, 0x03, 0x00], 10));

    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    /// mujina already sends this frame in its own encoder; the port has to
    /// produce the identical bytes for the two to agree.
    #[test]
    fn broadcast_chipid_matches_mujina_frame() {
        let frame = encode(&[0x52, 0x05, 0x00, 0x00, 0x0a]);
        assert_eq!(frame, vec![0x55, 0xaa, 0x52, 0x05, 0x00, 0x00, 0x0a]);
    }

    #[test]
    fn addresses_are_evenly_spaced() {
        assert_eq!(chip_address(1, 0), 0x00);
        assert_eq!(chip_address(2, 0), 0x00);
        assert_eq!(chip_address(2, 1), 0x80);
        assert_eq!(chip_address(5, 4), 0xcc);
    }

    /// cgminer logs `setting frequency all 300.00MHz (300.00) (120/2/4/0)`
    /// for a Compac A2 at 300 MHz; those four numbers are the PLL fields.
    #[test]
    fn frequency_fields_match_cgminer_for_300mhz() {
        let payload = frequency_payload(300.0);
        assert_eq!(payload[5], 120, "fa");
        assert_eq!(payload[6], 2, "fb");
        assert_eq!(payload[7], 0x40, "fc1=4, fc2=0");
    }

    #[test]
    fn frequency_fields_for_other_points() {
        // 425 MHz is where this rig's sticks were last run.
        let payload = frequency_payload(425.0);
        assert_eq!(payload[5], 170);
        assert_eq!(payload[6], 2);
        assert_eq!(payload[7], 0x40);

        // 200 MHz doubles and halves: fa stays 160.
        let payload = frequency_payload(200.0);
        assert_eq!(payload[5], 160);
        assert_eq!(payload[7], 0x41);

        // 500 MHz halves the base multiplier.
        let payload = frequency_payload(500.0);
        assert_eq!(payload[5], 100);
        assert_eq!(payload[6], 1);
        assert_eq!(payload[7], 0x40);
    }

    #[test]
    fn ticket_follows_the_chain_size() {
        // Small chain: never above the 5000-core rows.
        assert_eq!(ticket_mask(0.0, 1_280), 0xe0);
        assert_eq!(ticket_mask(0.0, 6_400), 0xf0);
        // Only a chain with more than 10 000 cores reaches 32/0xf8.
        assert_eq!(ticket_mask(0.0, 10_240), 0xf8);
        // A requested difficulty lower than a row keeps the row above it.
        assert_eq!(ticket_mask(1.0, 6_400), 0x00);
    }

    #[test]
    fn bring_up_order_is_stable() {
        let steps = bring_up_steps(1, 300.0, 0xe0);
        let names: Vec<_> = steps.iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            vec![
                "init1", "init2", "chainin", "chippy", "init3", "init4", "ticket", "init5",
                "init6", "core0", "core1", "prefreq", "freq", "pll", "hcn", "core2", "core3",
                "init7", "init8", "init8", "init9", "inita", "initb", "initc", "initd",
            ]
        );
    }

    #[test]
    fn every_frame_is_preamble_then_crc_terminated() {
        for s in bring_up_steps(2, 300.0, 0xe0) {
            assert_eq!(&s.frame[..2], &[0x55, 0xaa], "{} preamble", s.name);
            let payload = &s.frame[2..];
            let mut expected = payload.to_vec();
            let last = expected.len() - 1;
            expected[last] |= bmcrc(&payload[..], 8 * payload.len() - 8);
            assert_eq!(&s.frame[2..], &expected[..], "{} crc", s.name);
        }
    }
}
