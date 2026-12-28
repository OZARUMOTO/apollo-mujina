# FutureBit Apollo BTC Gen 1 — MSP 0xD166 Wire Protocol Specification

Reverse-engineered from the unstripped Linux x86_64 binary `apollo-miner`
(`09bb0bf 2021-11-22, msp ver 0xd166`, 290,720 bytes).

## 1. USB Serial Transport (`STMUsbSerial`)

- **Device:** STM32 Virtual COM Port (USB VID `0x0483`, PID `0x5740`), Linux `/dev/ttyACM0`.
- **Serial config:** `921600` baud (`0xe1000`), 8N1, raw mode (no flow control, no echo/canonical processing).
- **Transaction model:** Full-duplex chunked SPI-over-USB exchange of fixed `6144`-byte (`0x1800`) TX and RX frames:
  1. **Sync / ACK handshake:**
     - If bytes are already buffered in RX (`available() > 0`), skip writing `pfx_start` and read the 4-byte delayed ACK directly.
     - Otherwise, write 4-byte TX prefix: `[0x01, 0x02, 0x03, 0x04]` (`pfx_start`).
     - Read 4-byte RX ACK (timeout `2000 ms`): must equal `[0x05, 0x06, 0x07, 0x08]` (`0x08070605` LE).
  2. **Chunked full-duplex transfer (`6144` bytes = `0x1800`):**
     - Loop `offset = 0; offset < 6144; offset += chunk` where `chunk = min(63, 6144 - offset)` (`0x3f = 63` bytes to avoid STM32 USB FS 64-byte ZLP stall):
       - Write `tx_buf[offset .. offset + chunk]`.
       - Read exact `chunk` bytes into `rx_buf[offset .. offset + chunk]` (timeout `500 ms`).
     - Total chunks: 97 x 63 bytes + 1 x 33 bytes = 6144 bytes.
  3. On timeout or short read/ACK mismatch, close and reopen the serial port.

## 2. `MsPacket` Framing & Checksum

Each `6144`-byte TX/RX buffer is zero-filled and contains a sequence of back-to-back `MsPacket` messages, terminated by a sentinel message with `msg_id = 0xFFFF`, `msg_size = 0`.

| Offset | Size | Type | Field |
|---:|---:|---|---|
| `0x00` | 2 | `u16` LE | Magic = `0xABCD` (`[0xCD, 0xAB]`) |
| `0x02` | 2 | `u16` LE | Protocol version = `0xD166` (`[0x66, 0xD1]`) |
| `0x04` | 2 | `u16` LE | `msg_id` |
| `0x06` | 2 | `u16` LE | `msg_size` (payload byte count) |
| `0x08` | `msg_size` | `[u8]` | Payload |
| `0x08 + msg_size` | 4 | `u32` LE | Checksum (computed over `pkt[0 .. 8 + msg_size]`) |

Total message length on wire = `msg_size + 12` bytes.

### Exact Checksum Algorithm (from `MsPacket::hasMsg` / `MsPacket::pushMsg`)

```rust
pub fn msp_checksum(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0;
    for &b in bytes {
        crc = crc.rotate_left(8) ^ (b.rotate_right(3).wrapping_add(0x11) as u32);
    }
    crc
}
```

## 3. Master -> Slave Messages (`SlaveGate::prepareTxBuffer`)

### 3.1 `msg_id = 0x0001` — Master Configuration (`msg_size = 0x6C` = 108 bytes)

Default payload bytes (before applying uptime, overrides, and pool diff):
```
00: 00 00 00 00 00 00 02 00 02 00 02 00 04 00 14 00
10: 32 00 00 02 00 00 00 00 00 00 00 07 00 00 00 00
20: 00 00 00 00 00 00 20 f4 01 e8 03 14 3c 5a 03 46
30: 57 00 00 00 00 00 00 00 00 00 b8 0b f4 01 32 00
40: 00 00 50 00 00 00 01 00 00 00 64 00 00 00 14 00
50: 00 00 00 00 00 01 01 00 64 00 00 02 06 00 06 64
60: 00 01 20 09 0a 00 09 00 00 00 00 00
```

Key mapped fields:
| Offset | Size | Type | Default | CLI Flag / Description |
|---:|---:|---|---|---|
| `0x00` | 4 | `u32` LE | `0` | Master uptime in ms (`g_upTimer.elapsedMs()`) |
| `0x04` | 1 | `u8` | `0` | Reserved / flags |
| `0x14` | 1 | `u8` | `0` | `-pwc_clock_cfg` |
| `0x1b` | 1 | `u8` | `0x07` | `-user_slot_mask` |
| `0x20` | 1 | `u8` | `0` | `-user_brd_spi_mask` |
| `0x24` | 2 | `u16` LE | `0` | `-user_brd_btc_mask` (11-bit per-chip mask `0x7ff` per PWC chain!) |
| `0x26` | 1 | `u8` | `0x20` (32) | `-brd_ocp` (over-current protection per power line; ECO = `48`) |
| `0x2f` | 1 | `u8` | `70` (`0x46`) | `-oh_osc_temp_lo` (°C) |
| `0x30` | 1 | `u8` | `87` (`0x57`) | `-oh_osc_temp_hi` (°C) |
| `0x31` | 4 | `u32` LE | `0` | `-sd_no_dma` |
| `0x3e` | 4 | `u32` LE | `50` | `-fan_temp_low` (°C) |
| `0x42` | 4 | `u32` LE | `80` | `-fan_temp_hi` (°C) |
| `0x46` | 4 | `u32` LE | `1` | `-fan_pwm_low` (%) |
| `0x4a` | 4 | `u32` LE | `100` | `-fan_pwm_hi` (%) |
| `0x52` | 1 | `u8` | `0` | `-osc` (static oscillator register; ECO = `30`, safe low = `26`) |
| `0x53` | 1 | `u8` | `0` | `-oh_osc` (overheat fallback osc) |
| `0x55` | 1 | `u8` | `1` | `-osc_step` (osc ramp step) |
| `0x56` | 2 | `u16` LE | `1` | Slave slot enable flag (`config[0x501 + slave_id*2]`) |
| `0x58` | 2 | `u16` LE | `100` | `-jt` (base job time in ms) |
| `0x5a` | 1 | `u8` | `0` | `-ao_mode` (0 = static, 1 = auto-OSC) |
| `0x5b` | 1 | `u8` | `2` | `-ao_range_s` |
| `0x5c` | 1 | `u8` | `6` | `-ao_range_b` |
| `0x5f` | 2 | `u16` LE | `100` | `-ao_delay_t` (sec) |
| `0x61` | 1 | `u8` | `1` | `-ao_sol_d` |
| `0x62` | 1 | `u8` | `32` | `-ao_tps` |
| `0x63` | 1 | `u8` | `9` | `-ao_ml` |
| `0x68` | 4 | `u32` LE | `0` | Current pool difficulty |

### 3.2 `msg_id = 0x0003` — Stratum Mining Job (`msg_size = 0x65C` = 1628 bytes)

The STM32 slave constructs full block headers on-chip from the pre-hashed coinbase prefix midstate + coinbase tail + merkle branches, iterates `extranonce2` and `version` (if rolling) and `nonce` across all 44 ASICs!

| Offset | Size | Type | Field |
|---:|---:|---|---|
| `0x000` | 4 | `u32` LE | `difficulty` (pool share difficulty, >= 1) |
| `0x004` | 4 | `u32` LE | `job_id` (monotonic u32 >= 100; 0 = invalid/empty) |
| `0x008` | 32 | `[u8; 32]` | `prev_hash` (Stratum wire order, 32 raw bytes decoded from hex) |
| `0x028` | 1 | `u8` | `cb_midstate_blocks` = `(coinbase1.len() + extranonce1.len()) / 64` |
| `0x029` | 32 | `[u8; 32]` | `cb_midstate` (8 x `u32` LE SHA256 state after `cb_midstate_blocks` 64-byte blocks) |
| `0x049` | 2 | `u16` LE | `cb_tail_len` = `full_coinbase.len() - cb_midstate_blocks * 64` (<= 1024) |
| `0x04b` | 1024 | `[u8; 1024]` | `cb_tail` (`full_coinbase[cb_midstate_blocks*64..]`, zero-padded to 1024 bytes) |
| `0x44b` | 1 | `u8` | `en2_offset_in_tail` = `(coinbase1.len() + extranonce1.len()) % 64` |
| `0x44c` | 1 | `u8` | `en2_size` (`extranonce2_size`, typically 4 or 8) |
| `0x44d` | 1 | `u8` | `merkle_count` (0..=16) |
| `0x44e` | 512 | `[[u8; 32]; 16]` | `merkle_branches` (32 raw bytes each, zero-padded) |
| `0x64e` | 4 | `u32` LE | `version` (host u32, e.g. `0x20000000`) |
| `0x652` | 4 | `u32` LE | `nbits` (host u32, e.g. `0x17034219`) |
| `0x656` | 4 | `u32` LE | `ntime` (host u32, e.g. `0x676b...`) |
| `0x65a` | 1 | `u8` | `clean_jobs` (0 or 1) |
| `0x65b` | 1 | `u8` | Reserved/padding (0) |

### 3.3 `msg_id = 0xFFFF` — End of Packet (`msg_size = 0`)

## 4. Slave -> Master Messages (`SlaveGate::runTxRx`)

### 4.1 `msg_id = 0x0021` — Slave Info & Board Status (`msg_size = 0x9D` = 157 bytes)

| Payload Offset | Size | Type | Field |
|---:|---:|---|---|
| `0x00` | 12 | `[u8; 12]` | STM32 Unique ID (formatted as 24 uppercase hex chars) |
| `0x18` | 4 | `u32` LE | Slave firmware version (e.g. `0x13160100`) |
| `0x30` | 4 | `u32` LE | Fan 0 RPM |
| `0x35` | 1 | `u8` | `pwr_on` (0/1) |
| `0x36` | 1 | `u8` | `pwr_on_target` (0/1) |
| `0x37` | 1 | `i8` | `temperature` (°C, primary sensor) |
| `0x38` | 1 | `i8` | `temperature1` (°C, secondary sensor) |
| `0x3b` | 2 | `u16` LE | `rev_adc` (3980..=4030 -> Apollo-BTC rev 20) |
| `0x3d` | 1 | `u8` | `ocp` tripped flag |
| `0x49` | 4 | `u32` LE | `voltage_mv[0]` (rail 0 voltage in mV) |
| `0x4d` | 4 | `u32` LE | `voltage_mv[1]` (rail 1 voltage in mV) |
| `0x51` | 2 | `u16` LE | `current_ma[0]` (rail 0 current in mA) |
| `0x53` | 2 | `u16` LE | `current_ma[1]` (rail 1 current in mA) |
| `0x63` | 1 | `u8` | `osc` (active board oscillator) |
| `0x6a` | 1 | `u8` | `revision` (20 for Apollo-BTC Gen 1) |
| `0x6b` | 1 | `u8` | `spi_num` (1) |
| `0x6c` | 1 | `u8` | `spi_len` (4) |
| `0x6e` | 1 | `u8` | `pwr_num` (2) |
| `0x6f` | 1 | `u8` | `pwr_len` (2) |
| `0x70` | 1 | `u8` | `btc_num` (11; total chips = `spi_num * spi_len * btc_num` = 44) |
| `0x73` | 1 | `u8` | `spec_voltage` (12 V) |

Power calculation: `watts = (voltage_mv[0]/1000.0)*(current_ma[0]/1000.0) + (voltage_mv[1]/1000.0)*(current_ma[1]/1000.0)`.

### 4.2 `msg_id = 0x0023` — Solutions / Shares Ring Buffer (`msg_size = 0x328` = 808 bytes)

- `payload[0x00..0x08]`: 8-byte header
- `payload[0x08..0x328]`: **40 slots** x **20 bytes** each:
  - `+0x00` (`u32` LE): `job_id` (0 = empty slot)
  - `+0x04` (`u32` LE): `extranonce2` (first 4 bytes of extranonce2, remaining bytes 0 if `en2_size > 4`)
  - `+0x08` (`u32` LE): `ntime` (host u32; big-endian hex for Stratum)
  - `+0x0c` (`u32` LE): `nonce` (raw 4-byte wire order; `dataToHex` formats bytes 0..4 directly without bswap)
  - `+0x10` (`u32` LE): `version_bits` (if version rolling enabled, masked with `version_mask`)

Master keeps the previous 40-slot snapshot and emits any slot whose 20 bytes changed and `job_id != 0`.

### 4.3 Other Slave -> Master Messages
- `0x0022` (215 bytes): Extended slave/SPI statistics
- `0x0027` (98 bytes): Short PWC/alert block
- `0x0028` (4819 bytes): Per-PWC & per-chip `Btc16StatData` counters (solutions, errors, restarts, osc per chip). The board has 44 Bitfury Clarke ASICs (14 nm, part `B1549493-010`, not Bitmain); `Btc16` is only the struct name in stock firmware. Layout:
  - `0x00` `u8`: group (chain) count, up to 4
  - for chain `c` in `0..4`: a `0x323`-byte block at `0x36 + c * 0x323`
  - each block holds 11 records of `0x44` bytes, one per chip (4 x 11 = 44 chips)
  - fields in each record (`u8`/`u16`/`u32` LE): `osc`@`0x01`, `reads`@`0x02`, `sol`@`0x04`, `err`@`0x08`, `jobs`@`0x0c`, `js`@`0x10`, `jt`@`0x14`, `rst`@`0x16`, `se`@`0x1c`, `jse`@`0x1e`, `rej`@`0x20`, `pr`@`0x24`, `ok`@`0x28`, `hwe`@`0x2c`
- `0x0029` (217 bytes): PWC/board event list
- `0x002b` (1728 bytes): Extended board telemetry
- `0xFFFF` (0 bytes): End of packet
