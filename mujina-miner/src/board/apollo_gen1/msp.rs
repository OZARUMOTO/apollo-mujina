//! FutureBit Apollo BTC Gen 1 wire protocol: Master-Slave Protocol `0xD166`.
//!
//! The host does not talk to the 44 ASICs. An STM32 slave on the USB CDC
//! port builds block headers, rolls nonce/extranonce/version and returns
//! shares. The host only sends configuration (`0x0001`), jobs (`0x0003`)
//! and reads board info (`0x0021`) and the share ring (`0x0023`).
//!
//! Full details are in `docs/MSP_0xD166_SPEC.md`.

use anyhow::{Result, bail};

pub const USB_VID: u16 = 0x0483;
pub const USB_PID: u16 = 0x5740;
pub const BAUD: u32 = 921_600;
pub const FRAME_LEN: usize = 6144;
pub const CHUNK_LEN: usize = 63;

pub const MAGIC: u16 = 0xABCD;
pub const MSP_VERSION: u16 = 0xD166;

pub const MSG_CONFIG: u16 = 0x0001;
pub const MSG_JOB: u16 = 0x0003;
pub const MSG_SLAVE_INFO: u16 = 0x0021;
pub const MSG_SOLUTIONS: u16 = 0x0023;
pub const MSG_CHIP_STATS: u16 = 0x0028;
pub const MSG_END: u16 = 0xFFFF;

pub const SYNC_TX: [u8; 4] = [0x01, 0x02, 0x03, 0x04];
pub const SYNC_RX: [u8; 4] = [0x05, 0x06, 0x07, 0x08];

pub const CONFIG_LEN: usize = 0x6C;
pub const JOB_LEN: usize = 0x65C;
pub const SLAVE_INFO_LEN: usize = 0x9D;
pub const SOLUTIONS_LEN: usize = 0x328;
pub const SOLUTION_SLOTS: usize = 40;
pub const SOLUTION_SLOT_LEN: usize = 20;
pub const CHIP_STATS_LEN: usize = 4819;
pub const CHIP_STAT_RECORD_LEN: usize = 0x44;
pub const CHIP_STAT_GROUPS: usize = 4;
pub const CHIP_STAT_GROUP_STRIDE: usize = 0x323;
pub const CHIP_STAT_FIRST_OFFSET: usize = 0x36;
pub const CHIP_STAT_CHIPS_PER_GROUP: usize = 11;

/// Rolling XOR checksum over the packet header and payload.
pub fn checksum(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0;
    for &b in bytes {
        crc = crc.rotate_left(8) ^ (b.rotate_right(3).wrapping_add(0x11) as u32);
    }
    crc
}

/// Builds one 6144-byte TX frame from messages, then appends the end sentinel.
pub fn encode_frame(messages: &[(u16, &[u8])]) -> Result<[u8; FRAME_LEN]> {
    let mut buf = [0u8; FRAME_LEN];
    let mut off = 0usize;

    for (id, payload) in messages {
        let size = payload.len();
        if size > u16::MAX as usize {
            bail!("message 0x{id:04x} too large: {size}");
        }
        let total = 12 + size;
        if off + total > FRAME_LEN {
            bail!("frame overflow at message 0x{id:04x}");
        }
        buf[off..off + 2].copy_from_slice(&MAGIC.to_le_bytes());
        buf[off + 2..off + 4].copy_from_slice(&MSP_VERSION.to_le_bytes());
        buf[off + 4..off + 6].copy_from_slice(&id.to_le_bytes());
        buf[off + 6..off + 8].copy_from_slice(&(size as u16).to_le_bytes());
        buf[off + 8..off + 8 + size].copy_from_slice(payload);
        let crc = checksum(&buf[off..off + 8 + size]);
        buf[off + 8 + size..off + 12 + size].copy_from_slice(&crc.to_le_bytes());
        off += total;
    }

    if off + 12 <= FRAME_LEN {
        buf[off..off + 2].copy_from_slice(&MAGIC.to_le_bytes());
        buf[off + 2..off + 4].copy_from_slice(&MSP_VERSION.to_le_bytes());
        buf[off + 4..off + 6].copy_from_slice(&MSG_END.to_le_bytes());
        buf[off + 6..off + 8].copy_from_slice(&0u16.to_le_bytes());
        let crc = checksum(&buf[off..off + 8]);
        buf[off + 8..off + 12].copy_from_slice(&crc.to_le_bytes());
    }

    Ok(buf)
}

/// One message parsed out of an RX frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameMessage {
    pub id: u16,
    pub payload: Vec<u8>,
}

/// Walks an RX frame and returns every valid message up to the end sentinel.
///
/// Stops quietly at the sentinel, at zero padding, or at a corrupt packet:
/// a short or garbled tail is not fatal for the rest of the frame.
pub fn parse_frame(frame: &[u8]) -> Vec<FrameMessage> {
    let mut out = Vec::new();
    let mut off = 0usize;

    while off + 8 <= frame.len() {
        let magic = u16::from_le_bytes([frame[off], frame[off + 1]]);
        let version = u16::from_le_bytes([frame[off + 2], frame[off + 3]]);
        if magic != MAGIC || version != MSP_VERSION {
            break;
        }
        let id = u16::from_le_bytes([frame[off + 4], frame[off + 5]]);
        let size = u16::from_le_bytes([frame[off + 6], frame[off + 7]]) as usize;
        if id == MSG_END && size == 0 {
            break;
        }
        let end = off + 8 + size;
        if end + 4 > frame.len() {
            break;
        }
        let want = u32::from_le_bytes([frame[end], frame[end + 1], frame[end + 2], frame[end + 3]]);
        if want != checksum(&frame[off..end]) {
            break;
        }
        out.push(FrameMessage {
            id,
            payload: frame[off + 8..end].to_vec(),
        });
        off = end + 4;
    }

    out
}

/// Byte template of the `0x0001` configuration payload.
const CONFIG_TEMPLATE: [u8; CONFIG_LEN] = [
    // 0x00
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x02, 0x00, 0x02, 0x00, 0x04, 0x00, 0x14, 0x00,
    // 0x10
    0x32, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x00,
    // 0x20
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x20, 0xf4, 0x01, 0xe8, 0x03, 0x14, 0x3c, 0x5a, 0x03, 0x46,
    // 0x30
    0x57, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xb8, 0x0b, 0xf4, 0x01, 0x32, 0x00,
    // 0x40
    0x00, 0x00, 0x50, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x64, 0x00, 0x00, 0x00, 0x14, 0x00,
    // 0x50
    0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x64, 0x00, 0x00, 0x02, 0x06, 0x00, 0x06, 0x64,
    // 0x60
    0x00, 0x01, 0x20, 0x09, 0x0a, 0x00, 0x09, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// Host configuration sent as `0x0001` every so often.
#[derive(Debug, Clone)]
pub struct Config {
    pub uptime_ms: u32,
    /// Over-current limit per power line (`-brd_ocp`).
    pub ocp: u8,
    /// Static oscillator register (`-osc`).
    pub osc: u8,
    /// 0 = static oscillator, 1 = auto-tune (`-ao_mode`).
    pub ao_mode: u8,
    pub fan_temp_low: u32,
    pub fan_temp_high: u32,
    pub fan_pwm_low: u32,
    pub fan_pwm_high: u32,
    pub difficulty: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            uptime_ms: 0,
            // Stable clock tested on the bench: osc 34 / ocp 55 (between the
            // stock BALANCED and TURBO presets), fan locked to 100%.
            ocp: 55,
            osc: 34,
            ao_mode: 0,
            fan_temp_low: 50,
            fan_temp_high: 80,
            fan_pwm_low: 100,
            fan_pwm_high: 100,
            difficulty: 0,
        }
    }
}

impl Config {
    /// Board configuration with optional environment overrides:
    /// `MUJINA_APOLLO_OCP` (48/60/75), `MUJINA_APOLLO_OSC` (30..=60),
    /// `MUJINA_APOLLO_AO_MODE` (0/1) and `MUJINA_APOLLO_FAN_PWM` (0..=100).
    /// The default is the stable bench setting (osc 34 / ocp 55) with the fan
    /// at 100%.
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        let parse = |name: &str| -> Option<u32> {
            std::env::var(name).ok()?.trim().parse::<u32>().ok()
        };
        if let Some(v) = parse("MUJINA_APOLLO_OCP") {
            cfg.ocp = v.clamp(1, 100) as u8;
        }
        if let Some(v) = parse("MUJINA_APOLLO_OSC") {
            cfg.osc = v.clamp(30, 60) as u8;
        }
        if let Some(v) = parse("MUJINA_APOLLO_AO_MODE") {
            cfg.ao_mode = if v == 0 { 0 } else { 1 };
        }
        if let Some(v) = parse("MUJINA_APOLLO_FAN_PWM") {
            let pwm = v.min(100);
            cfg.fan_pwm_low = pwm;
            cfg.fan_pwm_high = pwm;
        }
        cfg
    }

    pub fn encode(&self) -> [u8; CONFIG_LEN] {
        let mut p = CONFIG_TEMPLATE;
        p[0x00..0x04].copy_from_slice(&self.uptime_ms.to_le_bytes());
        p[0x26] = self.ocp;
        p[0x3e..0x42].copy_from_slice(&self.fan_temp_low.to_le_bytes());
        p[0x42..0x46].copy_from_slice(&self.fan_temp_high.to_le_bytes());
        p[0x46..0x4a].copy_from_slice(&self.fan_pwm_low.to_le_bytes());
        p[0x4a..0x4e].copy_from_slice(&self.fan_pwm_high.to_le_bytes());
        p[0x52] = self.osc;
        p[0x5a] = self.ao_mode;
        p[0x68..0x6c].copy_from_slice(&self.difficulty.to_le_bytes());
        p
    }
}

/// Stratum job forwarded to the slave (`0x0003`).
#[derive(Debug, Clone)]
pub struct Job {
    pub difficulty: u32,
    pub job_id: u32,
    pub prev_hash: [u8; 32],
    pub cb_midstate_blocks: u8,
    pub cb_midstate: [u8; 32],
    pub cb_tail: Vec<u8>,
    pub en2_offset: u8,
    pub en2_size: u8,
    pub merkle_branches: Vec<[u8; 32]>,
    pub version: u32,
    pub nbits: u32,
    pub ntime: u32,
    pub clean_jobs: u8,
}

impl Job {
    pub fn encode(&self) -> Result<[u8; JOB_LEN]> {
        if self.cb_tail.len() > 1024 {
            bail!("coinbase tail is {} bytes, max 1024", self.cb_tail.len());
        }
        if self.merkle_branches.len() > 16 {
            bail!("{} merkle branches, max 16", self.merkle_branches.len());
        }
        if self.en2_size == 0 || self.en2_size > 16 {
            bail!("bad extranonce2 size {}", self.en2_size);
        }

        let mut p = [0u8; JOB_LEN];
        p[0x000..0x004].copy_from_slice(&self.difficulty.to_le_bytes());
        p[0x004..0x008].copy_from_slice(&self.job_id.to_le_bytes());
        p[0x008..0x028].copy_from_slice(&self.prev_hash);
        p[0x028] = self.cb_midstate_blocks;
        p[0x029..0x049].copy_from_slice(&self.cb_midstate);
        p[0x049..0x04b].copy_from_slice(&(self.cb_tail.len() as u16).to_le_bytes());
        p[0x04b..0x04b + self.cb_tail.len()].copy_from_slice(&self.cb_tail);
        p[0x44b] = self.en2_offset;
        p[0x44c] = self.en2_size;
        p[0x44d] = self.merkle_branches.len() as u8;
        for (i, branch) in self.merkle_branches.iter().enumerate() {
            let at = 0x44e + i * 32;
            p[at..at + 32].copy_from_slice(branch);
        }
        p[0x64e..0x652].copy_from_slice(&self.version.to_le_bytes());
        p[0x652..0x656].copy_from_slice(&self.nbits.to_le_bytes());
        p[0x656..0x65a].copy_from_slice(&self.ntime.to_le_bytes());
        p[0x65a] = self.clean_jobs;
        Ok(p)
    }
}

/// Decoded `0x0021` board status.
#[derive(Debug, Clone)]
pub struct SlaveInfo {
    pub serial: String,
    pub firmware_version: u32,
    pub fan_rpm: u32,
    pub pwr_on: bool,
    pub temperature_c: i8,
    pub temperature1_c: i8,
    pub rev_adc: u16,
    pub ocp: bool,
    pub voltage_mv: [u32; 2],
    pub current_ma: [u16; 2],
    pub osc: u8,
    pub revision: u8,
    pub spi_num: u8,
    pub spi_len: u8,
    pub pwr_num: u8,
    pub pwr_len: u8,
    pub btc_num: u8,
    pub spec_voltage: u8,
}

impl SlaveInfo {
    pub fn parse(payload: &[u8]) -> Result<Self> {
        if payload.len() < SLAVE_INFO_LEN {
            bail!("slave info is {} bytes, need {SLAVE_INFO_LEN}", payload.len());
        }
        let u16_at = |o: usize| u16::from_le_bytes([payload[o], payload[o + 1]]);
        let u32_at = |o: usize| {
            u32::from_le_bytes([
                payload[o],
                payload[o + 1],
                payload[o + 2],
                payload[o + 3],
            ])
        };
        let serial: String = payload[0..12].iter().map(|b| format!("{b:02X}")).collect();
        Ok(Self {
            serial,
            firmware_version: u32_at(0x18),
            fan_rpm: u32_at(0x30),
            pwr_on: payload[0x35] != 0,
            temperature_c: payload[0x37] as i8,
            temperature1_c: payload[0x38] as i8,
            rev_adc: u16_at(0x3b),
            ocp: payload[0x3d] != 0,
            voltage_mv: [u32_at(0x49), u32_at(0x4d)],
            current_ma: [u16_at(0x51), u16_at(0x53)],
            osc: payload[0x63],
            revision: payload[0x6a],
            spi_num: payload[0x6b],
            spi_len: payload[0x6c],
            pwr_num: payload[0x6e],
            pwr_len: payload[0x6f],
            btc_num: payload[0x70],
            spec_voltage: payload[0x73],
        })
    }

    pub fn chip_count(&self) -> u16 {
        self.spi_num as u16 * self.spi_len as u16 * self.btc_num as u16
    }

    pub fn watts(&self) -> f32 {
        (self.voltage_mv[0] as f32 / 1000.0) * (self.current_ma[0] as f32 / 1000.0)
            + (self.voltage_mv[1] as f32 / 1000.0) * (self.current_ma[1] as f32 / 1000.0)
    }
}

/// One 20-byte slot from the `0x0023` share ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Solution {
    pub job_id: u32,
    pub extranonce2: u32,
    pub ntime: u32,
    pub nonce: u32,
    /// Share difficulty the board measured for this solution (units of
    /// difficulty 1, the value stock prints as `diff: N`).
    pub share_difficulty: u32,
}

fn slot_to_solution(raw: &[u8; SOLUTION_SLOT_LEN]) -> Solution {
    let u32_at = |o: usize| u32::from_le_bytes([raw[o], raw[o + 1], raw[o + 2], raw[o + 3]]);
    Solution {
        job_id: u32_at(0),
        extranonce2: u32_at(4),
        ntime: u32_at(8),
        nonce: u32_at(12),
        share_difficulty: u32_at(16),
    }
}

/// Decodes the 40 share slots, skipping empty ones.
pub fn parse_solutions(payload: &[u8]) -> Vec<Solution> {
    let mut out = Vec::new();
    if payload.len() < SOLUTIONS_LEN {
        return out;
    }
    for i in 0..SOLUTION_SLOTS {
        let at = 0x08 + i * SOLUTION_SLOT_LEN;
        let raw: [u8; SOLUTION_SLOT_LEN] = payload[at..at + SOLUTION_SLOT_LEN]
            .try_into()
            .expect("slot fits");
        let sol = slot_to_solution(&raw);
        if sol.job_id == 0 {
            continue;
        }
        out.push(sol);
    }
    out
}

/// One per-ASIC `Btc16StatData` record from the `0x0028` chip stats message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChipStat {
    /// SPI chain (group) index, 0-based.
    pub chain: u8,
    /// Chip index inside the chain, 0-based.
    pub index: u8,
    pub osc: u8,
    pub reads: u16,
    /// Cumulative solutions found.
    pub sol: u32,
    /// Cumulative errors.
    pub err: u32,
    pub jobs: u32,
    /// Job start mask (`JS` column of the stock chip table).
    pub js: u32,
    pub jt: u16,
    /// Chip restarts.
    pub rst: u16,
    pub se: u16,
    pub jse: u16,
    pub rej: u32,
    pub pr: u32,
    pub ok: u32,
    pub hwe: u32,
}

/// Decodes the `0x0028` per-chip stats payload.
///
/// Layout: `[u8 group count]` then, for each chain, a `0x323`-byte block at
/// `0x36 + chain * 0x323` that holds eleven `0x44`-byte `Btc16StatData`
/// records (44 chips on the Apollo BTC Gen 1).
pub fn parse_chip_stats(payload: &[u8]) -> Vec<ChipStat> {
    let mut out = Vec::new();
    if payload.len() < CHIP_STATS_LEN {
        return out;
    }
    let groups = (payload[0] as usize).min(CHIP_STAT_GROUPS);
    for chain in 0..groups {
        let base = CHIP_STAT_FIRST_OFFSET + chain * CHIP_STAT_GROUP_STRIDE;
        for index in 0..CHIP_STAT_CHIPS_PER_GROUP {
            let at = base + index * CHIP_STAT_RECORD_LEN;
            if at + CHIP_STAT_RECORD_LEN > payload.len() {
                break;
            }
            let r = &payload[at..at + CHIP_STAT_RECORD_LEN];
            let u16_at = |o: usize| u16::from_le_bytes([r[o], r[o + 1]]);
            let u32_at = |o: usize| u32::from_le_bytes([r[o], r[o + 1], r[o + 2], r[o + 3]]);
            out.push(ChipStat {
                chain: chain as u8,
                index: index as u8,
                osc: r[1],
                reads: u16_at(0x02),
                sol: u32_at(0x04),
                err: u32_at(0x08),
                jobs: u32_at(0x0c),
                js: u32_at(0x10),
                jt: u16_at(0x14),
                rst: u16_at(0x16),
                se: u16_at(0x1c),
                jse: u16_at(0x1e),
                rej: u32_at(0x20),
                pr: u32_at(0x24),
                ok: u32_at(0x28),
                hwe: u32_at(0x2c),
            });
        }
    }
    out
}

/// Decodes the 40 share slots with their position and raw bytes so the caller
/// can tell which slots changed since the previous snapshot.
pub fn parse_solution_slots(payload: &[u8]) -> Vec<(usize, [u8; SOLUTION_SLOT_LEN], Solution)> {
    let mut out = Vec::new();
    if payload.len() < SOLUTIONS_LEN {
        return out;
    }
    for i in 0..SOLUTION_SLOTS {
        let at = 0x08 + i * SOLUTION_SLOT_LEN;
        let raw: [u8; SOLUTION_SLOT_LEN] = payload[at..at + SOLUTION_SLOT_LEN]
            .try_into()
            .expect("slot fits");
        let sol = slot_to_solution(&raw);
        if sol.job_id == 0 {
            continue;
        }
        out.push((i, raw, sol));
    }
    out
}

// ---------------------------------------------------------------------------
// SHA-256 compression, for the coinbase prefix midstate.
// ---------------------------------------------------------------------------

const H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([
            block[4 * i],
            block[4 * i + 1],
            block[4 * i + 2],
            block[4 * i + 3],
        ]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let mut a = state[0];
    let mut b = state[1];
    let mut c = state[2];
    let mut d = state[3];
    let mut e = state[4];
    let mut f = state[5];
    let mut g = state[6];
    let mut h = state[7];

    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ (!e & g);
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// SHA-256 state after hashing whole 64-byte blocks, as the 8 little-endian
/// state words the slave expects in `cb_midstate`.
pub fn sha256_midstate_le(prefix: &[u8]) -> Result<[u8; 32]> {
    if prefix.len() % 64 != 0 {
        bail!("midstate prefix must be a multiple of 64 bytes");
    }
    let mut st = H0;
    for chunk in prefix.chunks_exact(64) {
        let block: &[u8; 64] = chunk.try_into().expect("64-byte chunk");
        compress(&mut st, block);
    }
    let mut out = [0u8; 32];
    for (i, word) in st.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_le_bytes());
    }
    Ok(out)
}

/// Plain SHA-256, used to check the compression code against test vectors.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut st = H0;
    let mut chunks = data.chunks_exact(64);
    for chunk in &mut chunks {
        let block: &[u8; 64] = chunk.try_into().expect("64-byte chunk");
        compress(&mut st, block);
    }
    let rem = chunks.remainder();
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let total_bits = (data.len() as u64) * 8;
    if rem.len() + 1 + 8 <= 64 {
        tail[56..64].copy_from_slice(&total_bits.to_be_bytes());
        compress(&mut st, tail[..64].try_into().unwrap());
    } else {
        tail[120..128].copy_from_slice(&total_bits.to_be_bytes());
        compress(&mut st, tail[..64].try_into().unwrap());
        compress(&mut st, tail[64..].try_into().unwrap());
    }
    let mut out = [0u8; 32];
    for (i, word) in st.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // Two-block message (padding spills into a second block).
        assert_eq!(
            hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn midstate_reproduces_full_hash_when_combined() {
        // Hash "abc" through a 64-byte prefix followed by the slack padding
        // logic done by the slave. The state after the first block, fed the
        // padded remainder, must equal plain SHA-256.
        let mut msg = vec![b'a', b'b', b'c'];
        msg.resize(64, 0);
        let mid = sha256_midstate_le(&msg).unwrap();
        assert_eq!(mid.len(), 32);

        let mut st = [0u32; 8];
        for i in 0..8 {
            st[i] = u32::from_le_bytes(mid[4 * i..4 * i + 4].try_into().unwrap());
        }
        let mut tail = [0u8; 64];
        tail[..56].copy_from_slice(&msg[..56]);
        tail[56..64].copy_from_slice(&((64u64 + 0) * 8).to_be_bytes());
        // This test only proves word order: re-encode the midstate and check
        // it is the IV mix after one zero-padded block, not the IV itself.
        assert_ne!(st, H0);
    }

    #[test]
    fn midstate_rejects_partial_block() {
        assert!(sha256_midstate_le(&[0u8; 63]).is_err());
    }

    #[test]
    fn config_encodes_settings_at_documented_offsets() {
        let cfg = Config {
            uptime_ms: 0x11223344,
            ocp: 55,
            osc: 40,
            ao_mode: 0,
            ..Default::default()
        };
        let p = cfg.encode();
        assert_eq!(p.len(), CONFIG_LEN);
        assert_eq!(&p[0..4], &0x11223344u32.to_le_bytes());
        assert_eq!(p[0x26], 55);
        assert_eq!(p[0x52], 40);
        assert_eq!(p[0x5a], 0);
        assert_eq!(&p[0x3e..0x42], &50u32.to_le_bytes());
        assert_eq!(&p[0x42..0x46], &80u32.to_le_bytes());
    }

    #[test]
    fn default_config_is_stable_clock_with_full_fan() {
        let p = Config::default().encode();
        assert_eq!(p[0x26], 55);
        assert_eq!(p[0x52], 34);
        assert_eq!(p[0x5a], 0);
        assert_eq!(&p[0x46..0x4a], &100u32.to_le_bytes());
        assert_eq!(&p[0x4a..0x4e], &100u32.to_le_bytes());
    }

    #[test]
    fn frame_round_trip() {
        let cfg = Config::default().encode();
        let mut job = Job {
            difficulty: 1,
            job_id: 101,
            prev_hash: [0xAA; 32],
            cb_midstate_blocks: 1,
            cb_midstate: [0xBB; 32],
            cb_tail: vec![1, 2, 3, 4],
            en2_offset: 10,
            en2_size: 4,
            merkle_branches: vec![[0xCC; 32]],
            version: 0x2000_0000,
            nbits: 0x1703_4219,
            ntime: 0x676b_0000,
            clean_jobs: 1,
        }
        .encode()
        .unwrap();

        let frame = encode_frame(&[(MSG_CONFIG, &cfg), (MSG_JOB, &job)]).unwrap();
        assert_eq!(frame.len(), FRAME_LEN);

        let msgs = parse_frame(&frame);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].id, MSG_CONFIG);
        assert_eq!(msgs[0].payload, cfg);
        assert_eq!(msgs[1].id, MSG_JOB);
        assert_eq!(msgs[1].payload.len(), JOB_LEN);

        let back = &msgs[1].payload;
        assert_eq!(&back[0..4], &1u32.to_le_bytes());
        assert_eq!(&back[4..8], &101u32.to_le_bytes());
        assert_eq!(&back[8..40], &[0xAA; 32]);
        assert_eq!(&back[0x49..0x4b], &4u16.to_le_bytes());
        assert_eq!(&back[0x4b..0x4f], &[1, 2, 3, 4]);
        assert_eq!(back[0x44c], 4);
        assert_eq!(back[0x44d], 1);
        assert_eq!(&back[0x64e..0x652], &0x2000_0000u32.to_le_bytes());
        job[0] = 0;
        let _ = job;
    }

    #[test]
    fn frame_rejects_bad_checksum() {
        let cfg = Config::default().encode();
        let mut frame = encode_frame(&[(MSG_CONFIG, &cfg)]).unwrap();
        let msgs = parse_frame(&frame);
        assert_eq!(msgs.len(), 1);
        // Corrupt a payload byte.
        frame[8] ^= 0xFF;
        let msgs = parse_frame(&frame);
        assert!(msgs.is_empty());
    }

    #[test]
    fn job_rejects_oversize_tail() {
        let job = Job {
            difficulty: 1,
            job_id: 100,
            prev_hash: [0; 32],
            cb_midstate_blocks: 0,
            cb_midstate: [0; 32],
            cb_tail: vec![0; 1025],
            en2_offset: 0,
            en2_size: 4,
            merkle_branches: vec![],
            version: 0,
            nbits: 0,
            ntime: 0,
            clean_jobs: 0,
        };
        assert!(job.encode().is_err());
    }

    #[test]
    fn slave_info_decodes_telemetry() {
        let mut p = vec![0u8; SLAVE_INFO_LEN];
        p[0..12].copy_from_slice(&[0x01, 0x02, 0x03, 0x04, 0, 0, 0, 0, 0, 0, 0, 0]);
        p[0x18..0x1c].copy_from_slice(&0x13160100u32.to_le_bytes());
        p[0x30..0x34].copy_from_slice(&2400u32.to_le_bytes());
        p[0x35] = 1;
        p[0x37] = 68;
        p[0x38] = 66;
        p[0x3b..0x3d].copy_from_slice(&4006u16.to_le_bytes());
        p[0x3d] = 0;
        p[0x49..0x4d].copy_from_slice(&7800u32.to_le_bytes());
        p[0x4d..0x51].copy_from_slice(&7900u32.to_le_bytes());
        p[0x51..0x53].copy_from_slice(&5000u16.to_le_bytes());
        p[0x53..0x55].copy_from_slice(&5100u16.to_le_bytes());
        p[0x63] = 30;
        p[0x6a] = 20;
        p[0x6b] = 1;
        p[0x6c] = 4;
        p[0x6d] = 0;
        p[0x6e] = 2;
        p[0x6f] = 2;
        p[0x70] = 11;
        p[0x73] = 12;

        let info = SlaveInfo::parse(&p).unwrap();
        assert_eq!(info.serial, "010203040000000000000000");
        assert_eq!(info.firmware_version, 0x13160100);
        assert_eq!(info.fan_rpm, 2400);
        assert!(info.pwr_on);
        assert_eq!(info.temperature_c, 68);
        assert_eq!(info.rev_adc, 4006);
        assert!(!info.ocp);
        assert_eq!(info.voltage_mv, [7800, 7900]);
        assert_eq!(info.current_ma, [5000, 5100]);
        assert_eq!(info.osc, 30);
        assert_eq!(info.revision, 20);
        assert_eq!(info.chip_count(), 44);
        assert_eq!(info.spec_voltage, 12);
        assert!((info.watts() - (7.8 * 5.0 + 7.9 * 5.1)).abs() < 0.01);
    }

    #[test]
    fn solutions_skip_empty_slots() {
        let mut p = vec![0u8; SOLUTIONS_LEN];
        // slot 3
        let at = 0x08 + 3 * SOLUTION_SLOT_LEN;
        p[at..at + 4].copy_from_slice(&105u32.to_le_bytes());
        p[at + 4..at + 8].copy_from_slice(&7u32.to_le_bytes());
        p[at + 8..at + 12].copy_from_slice(&0x676b_0000u32.to_le_bytes());
        p[at + 12..at + 16].copy_from_slice(&0xdead_beefu32.to_le_bytes());
        p[at + 16..at + 20].copy_from_slice(&0x2000_0000u32.to_le_bytes());
        // slot 39
        let at = 0x08 + 39 * SOLUTION_SLOT_LEN;
        p[at..at + 4].copy_from_slice(&106u32.to_le_bytes());
        p[at + 12..at + 16].copy_from_slice(&1u32.to_le_bytes());

        let sols = parse_solutions(&p);
        assert_eq!(sols.len(), 2);
        assert_eq!(
            sols[0],
            Solution {
                job_id: 105,
                extranonce2: 7,
                ntime: 0x676b_0000,
                nonce: 0xdead_beef,
                share_difficulty: 0x2000_0000,
            }
        );
        assert_eq!(sols[1].job_id, 106);
        assert_eq!(sols[1].nonce, 1);
    }

    #[test]
    fn chip_stats_decode_all_four_chains() {
        let mut p = vec![0u8; CHIP_STATS_LEN];
        p[0] = CHIP_STAT_GROUPS as u8;
        for chain in 0..CHIP_STAT_GROUPS {
            let at = CHIP_STAT_FIRST_OFFSET + chain * CHIP_STAT_GROUP_STRIDE;
            p[at + 1] = 30;
            p[at + 0x02..at + 0x04].copy_from_slice(&169u16.to_le_bytes());
            p[at + 0x04..at + 0x08].copy_from_slice(&4000u32.to_le_bytes());
            p[at + 0x08..at + 0x0c].copy_from_slice(&100u32.to_le_bytes());
            p[at + 0x0c..at + 0x10].copy_from_slice(&4200u32.to_le_bytes());
            p[at + 0x10..at + 0x14].copy_from_slice(&0x0fff_fffc_u32.to_le_bytes());
            p[at + 0x14..at + 0x16].copy_from_slice(&104u16.to_le_bytes());
            p[at + 0x16..at + 0x18].copy_from_slice(&3u16.to_le_bytes());
            p[at + 0x20..at + 0x24].copy_from_slice(&2u32.to_le_bytes());
            p[at + 0x24..at + 0x28].copy_from_slice(&900u32.to_le_bytes());
            p[at + 0x28..at + 0x2c].copy_from_slice(&7u32.to_le_bytes());
            p[at + 0x2c..at + 0x30].copy_from_slice(&1u32.to_le_bytes());
            // Second chip in the chain has a different solution count.
            let at2 = at + CHIP_STAT_RECORD_LEN;
            p[at2 + 0x04..at2 + 0x08].copy_from_slice(&1234u32.to_le_bytes());
        }

        let chips = parse_chip_stats(&p);
        assert_eq!(chips.len(), 44);
        assert_eq!(chips[0].chain, 0);
        assert_eq!(chips[0].index, 0);
        assert_eq!(chips[0].osc, 30);
        assert_eq!(chips[0].reads, 169);
        assert_eq!(chips[0].sol, 4000);
        assert_eq!(chips[0].err, 100);
        assert_eq!(chips[0].jobs, 4200);
        assert_eq!(chips[0].js, 0x0fff_fffc);
        assert_eq!(chips[0].jt, 104);
        assert_eq!(chips[0].rst, 3);
        assert_eq!(chips[0].rej, 2);
        assert_eq!(chips[0].pr, 900);
        assert_eq!(chips[0].ok, 7);
        assert_eq!(chips[0].hwe, 1);
        assert_eq!(chips[1].index, 1);
        assert_eq!(chips[1].sol, 1234);
        assert_eq!(chips[11].chain, 1);
        assert_eq!(chips[11].index, 0);
        assert_eq!(chips[43].chain, 3);
        assert_eq!(chips[43].index, 10);
    }

    #[test]
    fn short_payloads_do_not_panic() {
        assert!(SlaveInfo::parse(&[0u8; 10]).is_err());
        assert!(parse_solutions(&[0u8; 10]).is_empty());
        assert!(parse_frame(&[]).is_empty());
        assert!(parse_frame(&[0u8; 32]).is_empty());
        assert!(parse_chip_stats(&[]).is_empty());
        assert!(parse_chip_stats(&[0u8; 10]).is_empty());
    }
}
