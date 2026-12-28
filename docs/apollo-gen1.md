# FutureBit Apollo BTC Gen 1 support

This fork adds open firmware support for the FutureBit Apollo BTC Gen 1
hashboard (44 ASICs) to Mujina, plus a live per-ASIC dashboard called
**OZ-OS**.

The short version: an STM32 on the board's USB port controls all 44 ASICs.
Stock `apollo-miner` talks to that STM32 with a small binary protocol called
MSP `0xD166`. We reverse-engineered that protocol, implemented it as a
Mujina board driver, and added chip-level telemetry and a web UI on top.

## Hardware layout

- USB CDC device: VID `0x0483`, PID `0x5740`, product string contains `SLV`.
- Serial: 921600 baud, 8N1, raw mode.
- Controller: STM32 slave that builds block headers, rolls extranonce2 and
  nonce, and hashes across 44 ASICs.
- ASICs: 44 x Bitfury Clarke (14 nm, part `B1549493-010`), in 4 SPI chains
  of 11 chips each. These are not Bitmain chips.
- Two 12 V power rails with voltage and current sensing, one fan, two
  temperature sensors.
- Stock firmware calls the chip statistics `Btc16` in its symbols. That is
  only a struct name; the board does not use 16 nm BM13xx chips.

## How we did it

### 1. Reverse engineering the stock firmware

We started from the stock Linux `apollo-miner` binary (unstripped, 2021-11,
MSP version `0xD166`). From its symbols and disassembly we wrote down the
wire protocol:

- Every exchange is a full-duplex 6144-byte frame at 921600 baud.
- The host writes a 4-byte sync prefix `01 02 03 04`; the slave answers with
  `05 06 07 08`.
- Data moves in 63-byte chunks: host writes a chunk, then reads the same
  number of bytes back. 63 bytes avoids the STM32 USB full-speed zero-length
  packet stall.
- A frame holds one or more messages with magic `0xABCD`, version `0xD166`,
  a 16-bit message id, a 16-bit payload size, the payload, and a rolling XOR
  checksum. A `0xFFFF` message ends the frame.

Messages used by the driver:

| Id | Direction | Size | Purpose |
|---|---:|---:|---|
| `0x0001` | host -> board | 108 bytes | configuration: clock (`osc`), over-current limit (`ocp`), fan, auto-tune mode |
| `0x0003` | host -> board | 1628 bytes | Stratum job: prev hash, coinbase midstate + tail, merkle branches, version, nbits, ntime |
| `0x0021` | board -> host | 157 bytes | board status: fan RPM, temperatures, rail voltage/current, osc, chip count |
| `0x0023` | board -> host | 808 bytes | share ring: 40 slots of extranonce2, ntime, nonce, share difficulty |
| `0x0028` | board -> host | 4819 bytes | per-chip counters for all 44 chips |

The full wire format is in [`MSP_0xD166_SPEC.md`](MSP_0xD166_SPEC.md).

### 2. Decoding the per-chip statistics (`0x0028`)

The `0x0028` payload was not documented anywhere. We collected captures from
stock firmware and matched them against the chip table that stock prints.
Each chip is a Bitfury Clarke ASIC (14 nm, part `B1549493-010`).

Layout:

- byte `0x00`: number of groups (chains), capped at 4
- for chain `c` in `0..4`: a `0x323`-byte block starting at
  `0x36 + c * 0x323`
- each block holds 11 records of `0x44` bytes (`Btc16StatData`), one per chip

Fields inside each record (little-endian):

| Offset | Size | Field |
|---:|---:|---|
| `0x01` | 1 | `osc` (oscillator setting) |
| `0x02` | 2 | `reads` |
| `0x04` | 4 | `sol` (cumulative solutions) |
| `0x08` | 4 | `err` (cumulative errors) |
| `0x0c` | 4 | `jobs` |
| `0x10` | 4 | `js` (job start mask) |
| `0x14` | 2 | `jt` (job time) |
| `0x16` | 2 | `rst` (chip restarts) |
| `0x1c` | 2 | `se` |
| `0x1e` | 2 | `jse` |
| `0x20` | 4 | `rej` |
| `0x24` | 4 | `pr` |
| `0x28` | 4 | `ok` |
| `0x2c` | 4 | `hwe` |

The board counts solutions at difficulty 1, the same unit as the stock chip
table. So each chip's hashrate comes from the change in `sol` over time:

```
chip_hashrate = delta(sol) * 2^32 / delta(t)
```

We smooth it with an EMA (0.7 old + 0.3 new). The sum of all 44 chip
hashrates matches the pool's measured board hashrate (about 1.2 TH/s on the
test unit). `sol` is cumulative and can survive a chip restart, so we use
rates and the `rst` counter, not `sol > 0`, to judge whether a chip is live.

### 3. The board driver

`mujina-miner/src/board/apollo_gen1/` has two files:

- `msp.rs`: frame encoder/decoder, checksum, config and job payload
  encoding, status/solutions/chip-stats decoding, and a small SHA-256 for
  the coinbase midstate. Has unit tests for every decoder.
- `mod.rs`: the `HashThread` implementation and worker loop, job building,
  share verification, per-chip telemetry, and board telemetry.

Key details that made it work:

- **Board detection:** match VID/PID and the `SLV` product string. Generic
  STM32 virtual COM ports are ignored.
- **Job building:** the slave rolls extranonce2 itself, so the coinbase tail
  reserves zero bytes at `en2_offset` and the host sends the SHA-256
  midstate of the aligned coinbase prefix. The previous block hash is sent
  in Stratum wire order (word-swapped), as stock does.
- **Share check:** the host rebuilds the 80-byte header from the coinbase
  template and the slot's `extranonce2`, `ntime`, `nonce`, checks it against
  the share target, and submits it. The nonce is byte-swapped on submit to
  match what the pool expects. A unit test checks this against a real
  captured board solution.
- **Boot and retry:** closing the serial port drops DTR and reboots the
  STM32. The worker keeps the port open through sync failures and retries
  instead of reconnecting.
- **Serial quirks:** `set_speed` on Linux also fills the input-speed bits,
  so the driver sets the output speed only. A tty keeps its speed across
  closes, so the driver briefly switches to 9600 baud before the target
  rate; this forces the kernel to send `SET_LINE_CODING` to the CDC device
  every time. See the small change in `transport/serial.rs`.
- **Telemetry:** board status (`0x0021`) feeds fan RPM, temperatures, rail
  voltage/current and power; `0x0028` feeds the 44-chip list. Both are
  published through the API as `boards[].chips`.

### 4. Hashrate reporting fix

The scheduler estimates hashrate from submitted shares in a 5-minute window.
When the pool raises vardiff to 2048 or 4096, shares get rare and that
estimate collapsed from about 1.2 TH/s to 300-500 GH/s even though the
chips kept working.

`SharedState::miner_telemetry()` in `src/api/server.rs` now replaces the
miner hashrate with the sum of per-chip hashrates when the boards report
them. Other boards (Bitaxe, Gekko, CPU) have no chip list and are unchanged.

### 5. OZ-OS dashboard

`mujina-miner/src/api/oz_os.html` is served at `/oz-os`, and `/` now
redirects there. It is a single static page that polls `/api/v0/miner` and
`/api/v0/boards`.

Design: pitch-black background, animated white dot starfield on a canvas,
white text and stats, and a per-chip grid with 4 chains of 11 chips. Each
chip card shows status, GH/s, error percent, solutions/errors, jobs, reads,
osc/jt and restarts/rejects. The fan tile shows the PWM percent and RPM.

Everything is local to the miner; no external assets or CDNs.

### 6. Settings panel (pool and clock)

A **SETTINGS** button in OZ-OS opens a panel backed by
`GET /api/v0/settings` and `PUT /api/v0/settings`:

- **Pool:** URL, worker (wallet) name and password.
- **Board tuning:** oscillator (`osc` 30-60), over-current limit (`ocp`
  1-100), auto-tune clock on/off, and fan PWM (0-100).
- **Presets:** ECO 30/48, DEFAULT 34/55, BALANCED 40/60, TURBO 50/75.

Settings are saved as JSON (atomic temp-file rename, so a power cut cannot
corrupt them) to the path in `MUJINA_SETTINGS_FILE`. The service uses
`/var/lib/mujina/settings.json`. On the first start, before any save, the
values come from the old environment variables (`MUJINA_POOL_*`,
`MUJINA_APOLLO_*`).

How changes apply without a restart:

- Clock and fan values are published on a watch channel. The Apollo worker
  copies them into the MSP `0x0001` config on every frame. Fan PWM and
  auto-tune apply at once. A static `osc` or `ocp` change closes and reopens
  the tty: DTR drops, the STM32 reboots, and it takes the new static values
  from the first config frame. The miner process and pool connection stay
  up.
- A pool change tells the pool supervisor to cancel the old Stratum source,
  clear old jobs, start a fresh connection with the new URL/user/pass, and
  update the source name shown in the UI. If a pool rejects the login, the
  source is retried every 5 seconds instead of leaving the miner stuck.
- Bad values are rejected with HTTP 400 and the old settings stay active.

## Clock and fan tuning

Stock `start_apollo.sh` presets use `-brd_ocp <ocp> -osc <osc>`:

| Preset | ocp | osc |
|---|---:|---:|
| ECO | 48 | 30 |
| BALANCED | 60 | 40 |
| TURBO | 75 | 50 |

We swept presets and auto-tune on the bench unit (Ubuntu, public-pool
`192.168.2.1:3333`, ambient about 25 °C):

| Setting | Hashrate | Temp | Power | Notes |
|---|---|---:|---:|---|
| osc 50 / ocp 75 | - | - | - | board stalled, duplicate-share rejects |
| osc 40 / ocp 60 | about 1.2 TH/s | 76 °C | 160 W | stable, no better than default |
| osc 40 / auto-tune | about 1.19 TH/s | - | - | 37 chips alive cumulative, no gain |
| **osc 34 / ocp 55** | **about 1.2-1.33 TH/s** | **71 °C** | **145 W** | **default** |
| osc 30 / ocp 48 | about 1.21 TH/s | 66 °C | - | 34 chips alive cumulative, cooler |

The driver default is `osc 34`, `ocp 55`, `ao_mode 0` (static clock), and
the fan locked at 100% (`fan_pwm_low = fan_pwm_high = 100`).

Environment overrides:

| Variable | Range | Meaning |
|---|---|---|
| `MUJINA_APOLLO_OSC` | 30-60 | static oscillator (`-osc`) |
| `MUJINA_APOLLO_OCP` | 1-100 | over-current limit (`-brd_ocp`) |
| `MUJINA_APOLLO_AO_MODE` | 0 or 1 | 0 = static clock, 1 = auto-tune |
| `MUJINA_APOLLO_FAN_PWM` | 0-100 | locks the fan to this PWM percent |

## Bench results and the limits of this unit

The test board has a hardware problem. 25 chips produce about 1.12-1.22
TH/s with normal restart counts. The other 19 chips restart constantly
(`rst` in the hundreds, up to over 1100) and together give only about
48 GH/s.

This is not caused by the driver. A capture of stock firmware on the same
unit shows the same pattern: 17 chips with `rst > 10`, only 39 of 44 chips
ever produce a solution, and about 33% errors at stock auto osc 24. Chips
that never produce a solution: chain 0 / chip 5, chain 1 / chips 0, 1, 5,
chain 2 / chips 4, 5, 10, and others.

So all 44 chips cannot be made stable in software. Check both 6-pin PCIe
power connectors and rails, and repair or replace the bad chips.

## Build and run

On the miner (Ubuntu, Debian, or similar):

```bash
sudo apt-get install libudev-dev libssl-dev
cargo build --release --bin mujina-minerd
```

Run against a pool:

```bash
sudo env MUJINA_API_LISTEN="0.0.0.0" \
  MUJINA_POOL_URL="stratum+tcp://<pool-host>:3333" \
  MUJINA_POOL_USER="<wallet>.<worker>" \
  MUJINA_POOL_PASS="x" \
  MUJINA_LOG="info" \
  ./target/release/mujina-minerd
```

Then open `http://<miner-ip>:7785/oz-os`. The API is on the same port:
`/api/v0/miner`, `/api/v0/boards`, `/swagger-ui`.

Stock `apollo-miner.service` and `apollo-guard.timer` must be stopped and
masked on the machine, or they will fight for the USB port.

## Files changed

| File | Change |
|---|---|
| `mujina-miner/src/board/apollo_gen1/msp.rs` | new: MSP protocol, decoders, SHA-256, tests |
| `mujina-miner/src/board/apollo_gen1/mod.rs` | new: board driver, worker, share check, telemetry |
| `mujina-miner/src/board/mod.rs` | register `apollo_gen1` |
| `mujina-miner/src/transport/serial.rs` | output-speed only and forced CDC line-coding update |
| `mujina-miner/src/api_client/types.rs` | `ChipTelemetry`, `BoardTelemetry.chips` |
| `mujina-miner/src/api/server.rs` | `/oz-os` route, `/` redirect, chip-sum hashrate, tests |
| `mujina-miner/src/api/oz_os.html` | new: OZ-OS live dashboard |
| `mujina-miner/src/board/bitaxe.rs`, `gekko.rs` | empty `chips` field |
| `docs/MSP_0xD166_SPEC.md` | new: wire protocol specification |
| `mujina-miner/src/settings.rs` | new: runtime settings store, validation, JSON save |
| `mujina-miner/src/api/v0.rs` | `GET`/`PUT /api/v0/settings` |
| `mujina-miner/src/daemon.rs` | settings load; pool supervisor for live pool changes |
| `mujina-miner/src/api/commands.rs`, `src/scheduler.rs` | source info update after a pool change |
| `mujina-miner/src/api/oz_os.html` | settings panel with pool, clock, fan and presets |

## What is next

- Run OZ-OS as a boot service (`oz-os.service`) so it survives a reboot.
- Document the remaining unused messages (`0x0022`, `0x0026`, `0x0027`,
  `0x0029`, `0x002b`).
- Verify the default clock on more boards. `osc 34 / ocp 55` is tuned on
  one unit with 19 bad chips.
- Test a healthy 44-chip board to confirm the full hashrate and the stock
  failure numbers do not repeat there.
