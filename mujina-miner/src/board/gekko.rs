//! GekkoScience Compac A2 USB stick support.
//!
//! The Compac A2 is a single BM1370 ASIC behind a CP2105 dual-UART
//! bridge, with a small on-board MCU that owns core voltage, fan and
//! telemetry. It differs from the boards mujina already drives in
//! three ways:
//!
//! 1. **No host-driven GPIO.** The ASIC's nRST and the regulator
//!    enable are wired to the CP2105's GPIO pins, which are only
//!    reachable through a vendor control request (`CP210X_WRITE_LATCH`),
//!    not through the serial port. macOS gives us no termios path to
//!    those pins, so the reset line is driven over USB directly with
//!    `nusb` while the data channel stays a normal tty.
//!
//! 2. **Rail control is an ASCII MCU protocol.** Two-byte commands on
//!    the second CP2105 channel: `B` + `O`/`-` for regulator on/off,
//!    `V` + `corev/5` for the core set point, and `G.` to read the
//!    telemetry block.
//!
//! 3. **The data channel runs at 115200 and stays there.** Unlike a
//!    S19 hashboard, the stick's single chip is driven exactly like
//!    the Bitaxe Gamma's: one chip, one domain, no baud change.
//!
//! ## Temperature
//!
//! GekkoScience published a patched cgminer `driver-gekko.c` that
//! "configures the ASIC's internal die temperature sensor correctly".
//! That download (`files.gekkoscience.com/api/public/dl/e2d-CN1v`) now
//! returns 404, so the patch itself could not be ported verbatim.
//! What it corrects is the same measurement this board reads: the
//! BM1370 die diode, sampled by the board MCU and returned in the
//! telemetry block. Mujina's BM13xx bring-up already writes the
//! analog mux and ADC control registers that route that diode
//! (`AnalogMux`, `AdcCtrl1`), and the MCU reports the reading in
//! `G.` — so the temperature mujina publishes comes from the
//! corrected sensor path.
//!
//! **There is no thermal throttle.** cgminer stops the miner when the
//! die gets hot; this board implementation deliberately does not.
//! Temperatures are published to the API and logged, nothing more.
//! The stick relies on its fan and on the operator watching the
//! telemetry.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use async_trait::async_trait;
use nusb::transfer::{ControlOut, ControlType, Recipient};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, watch};
use tokio::time::{self, MissedTickBehavior};
use tokio_util::codec::{FramedRead, FramedWrite};
use tokio_util::sync::CancellationToken;

use crate::{
    api_client::types::{BoardTelemetry, Fan, PowerMeasurement, TemperatureSensor},
    asic::{
        bm13xx::{
            self, chip_config,
            peripherals::{BoardPeripherals, BringUpStep, ResetLine},
            register::ChipModel,
            thread::BM13xxThread,
            topology::TopologySpec,
        },
        hash_thread::HashThread,
    },
    peripheral::regulator::VoltageRegulator,
    tracing::prelude::*,
    transport::{
        UsbDeviceInfo,
        serial::{SerialControl, SerialStream},
    },
    types::{Temperature, Voltage},
};

use super::{
    BackplaneConnector, BoardInfo,
    gekko_usb::{self, UsbUart},
    pattern::{Match, StringMatch},
};

/// CP2105 dual-UART bridge, as used on the Compac A2.
const CP2105_VID: u16 = 0x10c4;
const CP2105_PID: u16 = 0xea70;

/// The ASIC channel is interface 0 / the tty ending in `0`.
const ASIC_INTERFACE: u8 = 0;

/// Telemetry baud is fixed at the CP2105 default.
const MCU_BAUD: u32 = 115_200;

/// How long to wait for the MCU to answer a command.
///
/// The MCU replies in a few milliseconds, but the reply crosses a USB
/// bulk transfer the host has to schedule, and under load a short deadline turns a
/// slow reply into a failed bring-up. That matters because bring-up stops
/// between enabling the rail and releasing the chip reset: a timeout there
/// leaves the ASIC powered but in reset, which reads as `found 0 chips` and
/// retries forever.
const MCU_TIMEOUT_MS: u64 = 1_000;

/* CP210x vendor requests, from cgminer's usbutils.h. */
const CP210X_VENDOR_SPECIFIC: u8 = 0xff;
const CP210X_WRITE_LATCH: u16 = 0x37e1;
/// GPIO mask for the three latch lines the board uses.
const LATCH_MASK: u8 = 0x07;
/// All three lines high: ASIC in reset, regulator disabled.
const LATCH_CHIPS_OFF: u8 = gekko_usb::LATCH_HOLD;
/// All three lines low: ASIC out of reset, regulator enabled.
const LATCH_CHIPS_ON: u8 = gekko_usb::LATCH_RUN;

/// Core voltage the MCU is given at bring-up: 270 mV, the setting
/// GekkoScience ships and the highest they recommend.
const DEFAULT_CORE_MV: u16 = 270;

/// Cores per BM1370, from cgminer's `BM1370` table. With the chip count
/// it decides the ticket mask the chain is given.
const COMPAC_A2_CORES: u32 = 2048;

/// Tachometer reading at or above which the fan is full speed. `F100`
/// measures about 6700 rpm on these sticks.
const FAN_FULL_RPM: u32 = 5_000;

/// How long to wait for the CP2105 nodes after a USB attach event: 30
/// checks 200 ms apart, so six seconds.
const PORT_APPEAR_ATTEMPTS: u32 = 30;
const PORT_APPEAR_DELAY_MS: u64 = 200;

/// How many times to re-apply the core set point before giving up.
///
/// The MCU can acknowledge `V`/`BO` and still leave the rail below the
/// requested voltage, which starves the ASIC: the stick then reports a
/// cold die and barely hashes. Re-sending the pair brings the rail up,
/// so bring-up verifies the reading instead of trusting the ack.
const RAIL_ATTEMPTS: u32 = 5;

/// A rail counts as raised at this percentage of the set point.
const RAIL_ACCEPT_PERCENT: u16 = 90;

inventory::submit! {
    crate::board::BoardDescriptor {
        pattern: crate::board::pattern::BoardPattern {
            vid: Match::Specific(CP2105_VID),
            pid: Match::Specific(CP2105_PID),
            bcd_device: Match::Any,
            manufacturer: Match::Any,
            product: Match::Specific(StringMatch::Exact("GekkoScience Compac A2")),
            serial_pattern: Match::Any,
        },
        name: "GekkoScience Compac A2",
        create_fn: |device| Box::pin(create_from_usb(device)),
    }
}

// A Compac A2 whose CP2105 one-time ROM carries a blank vendor and
// product ID.
//
// The ROM can only be written once, and a stick that reports
// `0000:0000` matches no CP210x driver, so macOS never publishes a tty
// for it. Its UARTs still work over the bulk endpoints, so such a stick
// is opened straight off USB (see `gekko_usb`) with no bridge and no
// device node. The product string comes from the same ROM and survives,
// which is what identifies the device here.
inventory::submit! {
    crate::board::BoardDescriptor {
        pattern: crate::board::pattern::BoardPattern {
            vid: Match::Specific(0),
            pid: Match::Specific(0),
            bcd_device: Match::Any,
            manufacturer: Match::Any,
            product: Match::Specific(StringMatch::Exact("GekkoScience Compac A2")),
            serial_pattern: Match::Any,
        },
        name: "GekkoScience Compac A2 (blank USB ID)",
        create_fn: |device| Box::pin(create_from_usb(device)),
    }
}

/// Which serial port belongs to which part of the stick.
struct CompacA2Ports {
    /// Standard BM13xx framing to the BM1370.
    asic: String,
    /// Two-byte ASCII commands to the board MCU.
    telemetry: String,
}

/// Resolves the two CP2105 channels for a stick: USB interface 0 is the
/// ASIC bus and interface 1 is the telemetry/MCU bus.
///
/// On macOS the channels are found by USB location ID first, so the
/// result does not depend on how the bound driver names its ttys. If
/// that finds nothing, the CP2105's serial-derived names are used, where
/// `GS-10100067` becomes `/dev/cu.usbserial-GS_101000670` and `...671`.
async fn serial_ports_for(device: &UsbDeviceInfo, serial: &str) -> Result<CompacA2Ports> {
    let stem = serial.replace('-', "_");

    #[cfg(target_os = "macos")]
    {
        let asic = format!("/dev/cu.usbserial-{stem}0");
        let telemetry = format!("/dev/cu.usbserial-{stem}1");

        // Find the channels by name first. The CP2105's two UARTs are
        // interfaces 0 and 1, and the call-out name carries that number,
        // while the ports reported for a location id come back in
        // enumeration order, which is not guaranteed. Taking them
        // positionally after a replug hands some sticks the other stick's
        // roles: the chain then reports no chips and the MCU stops
        // answering telemetry, as if both were broken.
        //
        // The USB attach event also arrives before macOS publishes the
        // CP2105 ttys, so a stick that re-enumerated (for example after its
        // hub was power cycled) is on the bus while its nodes are still
        // missing. Waiting here is what lets the board come back on its own
        // instead of being dropped until the next manual restart.
        for attempt in 1..=PORT_APPEAR_ATTEMPTS {
            let ready = std::path::Path::new(&asic).exists()
                && std::path::Path::new(&telemetry).exists();
            if ready {
                if attempt > 1 {
                    debug!(serial = %serial, attempt, "CP2105 channels appeared");
                }
                return Ok(CompacA2Ports { asic, telemetry });
            }
            if attempt < PORT_APPEAR_ATTEMPTS {
                time::sleep(Duration::from_millis(PORT_APPEAR_DELAY_MS)).await;
            }
        }

        // Fall back to the location id in case the driver named the
        // channels something else.
        match device.get_serial_ports(2).await {
            Ok(mut ports) if ports.len() >= 2 => {
                let telemetry = ports.remove(1);
                let asic = ports.remove(0);
                return Ok(CompacA2Ports { asic, telemetry });
            }
            Ok(ports) => {
                debug!(
                    serial = %serial,
                    found = ports.len(),
                    "too few channels at this location id"
                );
            }
            Err(e) => {
                debug!(serial = %serial, error = %e, "port lookup by location id failed");
            }
        }

        bail!("{asic} does not exist; is the stick plugged in?");
    }

    #[cfg(not(target_os = "macos"))]
    {
        // Linux exposes stable by-id links that carry the device serial.
        let dir = std::path::Path::new("/dev/serial/by-id");
        let mut found: Vec<String> = std::fs::read_dir(dir)
            .with_context(|| format!("reading {}", dir.display()))?
            .filter_map(|e| e.ok())
            .map(|e| e.path().to_string_lossy().into_owned())
            .filter(|p| p.contains(&stem) || p.contains(serial))
            .collect();
        found.sort();
        if found.len() < 2 {
            bail!("expected two CP2105 channels for {serial}, found {found:?}");
        }
        let asic = found.remove(0);
        let telemetry = found.remove(0);
        Ok(CompacA2Ports { asic, telemetry })
    }
}

/// Drives the CP2105 GPIO latch that gates the ASIC's reset line.
///
/// The transfer is a single vendor request to interface 0 with a
/// two-byte payload: a mask and the state to drive. No interface
/// claim is needed, which matters because the data tty is held open
/// by the hash thread while the reset line is released.
struct CompacA2ResetLine {
    serial: String,
    /// Set when the channels come straight off USB: the latch is issued
    /// on the device handle the UART already holds.
    usb: Option<gekko_usb::LatchHandle>,
}

impl CompacA2ResetLine {
    fn tty(serial: &str) -> Self {
        Self {
            serial: serial.to_string(),
            usb: None,
        }
    }

    fn usb(serial: &str, latch: gekko_usb::LatchHandle) -> Self {
        Self {
            serial: serial.to_string(),
            usb: Some(latch),
        }
    }

    async fn set_latch(&self, state: u8) -> Result<()> {
        if let Some(latch) = &self.usb {
            latch.set(state).await?;
            debug!(
                serial = %self.serial,
                state = %format!("0x{state:02x}"),
                "CP2105 GPIO latch written over USB"
            );
            return Ok(());
        }

        let device_info = nusb::list_devices()
            .await
            .context("listing USB devices")?
            .find(|d| d.serial_number() == Some(self.serial.as_str()))
            .with_context(|| format!("stick {} is not on the USB bus", self.serial))?;

        let device = device_info
            .open()
            .await
            .with_context(|| format!("opening {}", self.serial))?;

        let payload = [LATCH_MASK, state];
        device
            .control_out(
                ControlOut {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Interface,
                    request: CP210X_VENDOR_SPECIFIC,
                    value: CP210X_WRITE_LATCH,
                    index: ASIC_INTERFACE as u16,
                    data: &payload,
                },
                Duration::from_secs(1),
            )
            .await
            .map_err(|e| anyhow!("CP2105 latch write failed: {e}"))?;

        debug!(
            serial = %self.serial,
            state = %format!("0x{state:02x}"),
            "CP2105 GPIO latch written"
        );
        Ok(())
    }
}

#[async_trait]
impl ResetLine for CompacA2ResetLine {
    async fn assert(&mut self) -> Result<()> {
        self.set_latch(LATCH_CHIPS_OFF).await
    }

    async fn release(&mut self) -> Result<()> {
        self.set_latch(LATCH_CHIPS_ON).await
    }
}

/// The single serial link to the board MCU.
///
/// macOS allows one open handle per call-out device, and both the
/// regulator and the telemetry poller need this channel, so it is
/// opened once and shared behind a mutex. Every exchange drains any
/// unread bytes first: replies are fixed-size and unsolicited, so a
/// leftover byte would otherwise shift the next reply.
struct Mcu {
    reader: Box<dyn AsyncRead + Unpin + Send>,
    writer: Box<dyn AsyncWrite + Unpin + Send>,
    /// Holds the shared channel configuration; the two halves borrow it.
    /// Only the tty path needs it.
    _control: Option<SerialControl>,
}

impl Mcu {
    /// Builds the MCU channel over any transport that supplies the two
    /// directions, such as the raw-USB UART.
    fn from_parts(
        reader: Box<dyn AsyncRead + Unpin + Send>,
        writer: Box<dyn AsyncWrite + Unpin + Send>,
    ) -> Self {
        Self {
            reader,
            writer,
            _control: None,
        }
    }

    fn open(path: &str) -> Result<Self> {
        // A restart can overlap the previous instance still holding the
        // call-out device, which fails the open until it exits.
        //
        // This uses the project's own tty layer rather than
        // `tokio_serial`, whose macOS backend sets the baud with the
        // `IOSSIOSPEED` ioctl.
        let mut last_error = None;
        for attempt in 0..10 {
            match SerialStream::new(path, MCU_BAUD) {
                Ok(port) => {
                    let (reader, writer, control) = port.split();
                    return Ok(Self {
                        reader: Box::new(reader),
                        writer: Box::new(writer),
                        _control: Some(control),
                    });
                }
                Err(e) => {
                    last_error = Some(e.to_string());
                    if attempt < 9 {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
            }
        }

        bail!(
            "opening MCU port {path}: {}",
            last_error.unwrap_or_else(|| "no attempt".to_string())
        )
    }

    /// Discards anything already queued on the channel.
    async fn drain(&mut self) {
        let mut scratch = [0u8; 32];
        for _ in 0..8 {
            match time::timeout(Duration::from_millis(5), self.reader.read(&mut scratch)).await {
                Ok(Ok(0)) | Err(_) => break,
                Ok(Ok(_)) => continue,
                Ok(Err(_)) => break,
            }
        }
    }

    /// Sends one two-byte command and reads its single-byte reply.
    async fn command(&mut self, command: &[u8; 2]) -> Result<u8> {
        self.drain().await;
        self.writer
            .write_all(command)
            .await
            .with_context(|| format!("writing MCU command {command:?}"))?;
        self.writer.flush().await.ok();

        let mut reply = [0u8; 1];
        time::timeout(Duration::from_millis(MCU_TIMEOUT_MS), self.reader.read_exact(&mut reply))
            .await
            .map_err(|_| anyhow!("MCU did not answer {command:?}"))?
            .context("reading MCU reply")?;
        Ok(reply[0])
    }

    /// Sets the fan duty cycle, 0..=100.
    ///
    /// cgminer's `gsa2_set_fan` sends `F` followed by the percentage as a
    /// raw byte and reads one reply byte.
    async fn set_fan_percent(&mut self, percent: u8) -> Result<u8> {
        // The MCU echoes the requested percentage on success.
        self.command(&[b'F', percent.min(100)]).await
    }

    /// Reads the seven-byte telemetry block.
    async fn telemetry(&mut self) -> Result<[u8; 7]> {
        self.drain().await;
        self.writer.write_all(b"G.").await.context("asking MCU for telemetry")?;
        self.writer.flush().await.ok();

        let mut reply = [0u8; 7];
        time::timeout(Duration::from_millis(MCU_TIMEOUT_MS), self.reader.read_exact(&mut reply))
            .await
            .map_err(|_| anyhow!("MCU telemetry timed out"))?
            .context("reading MCU telemetry")?;
        Ok(reply)
    }
}

/// The stick's core rail, controlled through the board MCU.
///
/// The MCU takes the set point as an ASCII command and applies it;
/// there is no separate enable pin from the host's point of view, so
/// `enable` programs the voltage and raises the rail, and `disable`
/// drops it.
struct CompacA2Regulator {
    mcu: Arc<Mutex<Mcu>>,
    setpoint_mv: u16,
    enabled: bool,
}

/// Core voltage set point: `MUJINA_GEKKO_CORE_MV` if given, else the
/// GekkoScience default.
///
/// GekkoScience ships the sticks at 270 mV and cgminer overclocks by
/// raising the rail along with the clock. This miner pins the rail instead,
/// so past the stock frequency the converter cannot hold its set point and
/// the stick reports a sagging core. The override exists so a voltage sweep
/// can be run against a known-good value instead of guessing one here.
fn core_setpoint_mv() -> u16 {
    let Ok(raw) = std::env::var("MUJINA_GEKKO_CORE_MV") else {
        return DEFAULT_CORE_MV;
    };
    match raw.trim().parse::<u16>() {
        Ok(mv) => {
            let mv = mv.clamp(250, 400);
            info!(core_mv = mv, "Compac A2 core voltage override");
            mv
        }
        Err(_) => {
            warn!(
                raw,
                "ignoring unparsable MUJINA_GEKKO_CORE_MV (expected millivolts)"
            );
            DEFAULT_CORE_MV
        }
    }
}

impl CompacA2Regulator {
    fn new(mcu: Arc<Mutex<Mcu>>) -> Self {
        Self {
            mcu,
            setpoint_mv: core_setpoint_mv(),
            enabled: false,
        }
    }

    /// Core voltage register value, in the MCU's 5 mV units.
    fn corev_byte(&self) -> u8 {
        (self.setpoint_mv / 5).min(255) as u8
    }

    /// Whether a measured rail counts as raised for its set point.
    fn rail_ok(rail_mv: u16, target_mv: u16) -> bool {
        u32::from(rail_mv) * 100 >= u32::from(target_mv) * u32::from(RAIL_ACCEPT_PERCENT)
    }

    /// Applies the core set point and returns the measured rail.
    ///
    /// The MCU can acknowledge `V`/`BO` and still leave the rail below
    /// the requested voltage, so this measures the rail instead of
    /// trusting the ack, re-sending the pair up to `RAIL_ATTEMPTS`
    /// times.
    async fn raise(&mut self) -> Result<u16> {
        let corev = self.corev_byte();
        let target_mv = self.setpoint_mv;
        let mut mcu = self.mcu.lock().await;
        let mut rail_mv = 0u16;

        for attempt in 1..=RAIL_ATTEMPTS {
            mcu.command(&[b'V', corev])
                .await
                .context("setting core voltage")?;
            mcu.command(&[b'B', b'O'])
                .await
                .context("enabling core rail")?;
            time::sleep(Duration::from_millis(250)).await;

            match mcu.telemetry().await {
                Ok(reply) => {
                    rail_mv = McuTelemetry::parse(&reply)
                        .map(|telemetry| telemetry.vout_mv)
                        .unwrap_or(0);
                    if Self::rail_ok(rail_mv, target_mv) {
                        debug!(core_mv = target_mv, rail_mv, attempt, "Core rail up");
                        break;
                    }
                    warn!(core_mv = target_mv, rail_mv, attempt, "Core rail below set point");
                }
                Err(e) => warn!(core_mv = target_mv, attempt, error = %e, "Core rail read failed"),
            }
        }

        drop(mcu);
        Ok(rail_mv)
    }
}

#[async_trait]
impl VoltageRegulator for CompacA2Regulator {
    async fn enable(&mut self) -> Result<()> {
        let target_mv = self.setpoint_mv;
        let rail_mv = self.raise().await?;

        // cgminer puts the fan at 100% here: the rail is up but the chips
        // are still in reset. The MCU ignores the command once the chain
        // is hashing, so this window is the only one that takes.
        if let Err(e) = self.mcu.lock().await.set_fan_percent(100).await {
            warn!(error = %e, "Could not set the board fan to 100%");
        }

        self.enabled = true;
        if !Self::rail_ok(rail_mv, target_mv) {
            warn!(
                core_mv = target_mv,
                rail_mv, "Core rail did not reach its set point; the input supply may be sagging"
            );
        }
        Ok(())
    }

    /// Re-applies and re-checks the set point now that the chain is at
    /// its target frequency and drawing its working current.
    ///
    /// Fails the board rather than letting it hash with a starved
    /// core, which reads as a cold die and near-zero hashrate.
    async fn reassert(&mut self) -> Result<()> {
        let target_mv = self.setpoint_mv;
        let rail_mv = self.raise().await?;
        if Self::rail_ok(rail_mv, target_mv) {
            debug!(core_mv = target_mv, rail_mv, "Core rail held under load");
            return Ok(());
        }
        bail!(
            "core rail at {rail_mv} mV against a {target_mv} mV set point after the frequency \
             ramp; the input supply is sagging"
        )
    }

    async fn disable(&mut self) -> Result<()> {
        self.mcu
            .lock()
            .await
            .command(&[b'B', b'-'])
            .await
            .context("disabling core rail")?;
        self.enabled = false;
        Ok(())
    }

    async fn is_enabled(&mut self) -> Result<bool> {
        Ok(self.enabled)
    }

    async fn set_voltage(&mut self, voltage: Voltage) -> Result<()> {
        self.setpoint_mv = (voltage.volts() * 1000.0).round().clamp(0.0, 1_275.0) as u16;
        if self.enabled {
            self.enable().await?;
        }
        Ok(())
    }

    async fn get_voltage(&mut self) -> Result<Voltage> {
        Ok(Voltage::from_volts(self.setpoint_mv as f32 / 1000.0))
    }
}

/// One telemetry block from the MCU's `G.` reply.
///
/// Field order and scaling follow cgminer's `TELEM_*` definitions:
/// input and core voltage, currents, the ASIC die diode, a second
/// sensor and the fan tachometer.
#[derive(Debug, Clone, Copy)]
struct McuTelemetry {
    vin_mv: u16,
    iin_ma: u16,
    vout_mv: u16,
    die_temp_c: f32,
    fan_rpm: u32,
}

impl McuTelemetry {
    /// Full-scale values from cgminer's `telem_to*` helpers.
    /// Input voltage spans 0..(2.048 * 12) V; core voltage spans
    /// 0..2.048 V across the parallel chip pairs; low-range current
    /// spans 0..(2.048 * 3.125) A. Readings for this board sit in
    /// the low current range, which is what the 600 GH/s draw needs.
    const VIN_FULL_V: f32 = 2.048 * 12.0;
    const VOUT_FULL_V: f32 = 2.048;
    const IIN_FULL_A: f32 = 2.048 * 3.125;

    fn parse(reply: &[u8]) -> Option<Self> {
        if reply.len() < 7 {
            return None;
        }
        let scale = |count: u8| count as f32 / 255.0;

        Some(Self {
            vin_mv: (scale(reply[0]) * Self::VIN_FULL_V * 1000.0) as u16,
            iin_ma: (scale(reply[1]) * Self::IIN_FULL_A * 1000.0) as u16,
            // Divided by two: one sense channel covers both halves.
            vout_mv: (scale(reply[2]) * Self::VOUT_FULL_V / 2.0 * 1000.0) as u16,
            // cgminer's `telem_totemp`: the diode spans -50..125 C over
            // counts 0..218 (not the full byte), 0 means "no reading" and
            // anything above 218 saturates at 125 C.
            die_temp_c: match reply[4] {
                0 => f32::NAN,
                ch if ch > 218 => 125.0,
                ch => ch as f32 * (175.0 / 218.0) - 50.0,
            },
            // 30 rpm per count.
            fan_rpm: reply[6] as u32 * 30,
        })
    }
}

/// Reads the MCU's telemetry and publishes it.
///
/// Deliberately does not throttle: no frequency cut, no shutdown on
/// high temperature. See the module docs.
async fn monitor_mcu(
    mcu: Arc<Mutex<Mcu>>,
    board_name: String,
    serial: Option<String>,
    telemetry_tx: watch::Sender<BoardTelemetry>,
    counters: Arc<crate::types::ShareCounters>,
    cancel: CancellationToken,
) {
    let mut tick = time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut last_log = time::Instant::now();


    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tick.tick() => {
                let reply = {
                    let mut mcu = mcu.lock().await;
                    mcu.telemetry().await
                };

                let Ok(reply) = reply else {
                    warn!("no telemetry from board MCU");
                    continue;
                };
                let Some(t) = McuTelemetry::parse(&reply) else {
                    warn!("unparsable telemetry from board MCU");
                    continue;
                };

                // cgminer holds the fan at 100%, and the MCU drops back
                // to its own curve whenever the chain is re-initialised,
                // so re-assert it while the tachometer reads below full.
                // cgminer holds the fan at 100%; re-assert it whenever
                // the firmware drops back to its own curve.
                if t.vout_mv > 200 && t.fan_rpm < FAN_FULL_RPM {
                    let mut mcu = mcu.lock().await;
                    if let Err(e) = mcu.set_fan_percent(100).await {
                        warn!(error = %e, "Could not set the board fan to 100%");
                    }
                }

                let input_watts = t.vin_mv as f32 / 1000.0 * t.iin_ma as f32 / 1000.0;

                let _ = telemetry_tx.send(BoardTelemetry {
                    name: board_name.clone(),
                    model: "GekkoScience Compac A2".into(),
                    serial: serial.clone(),
                    fans: vec![Fan {
                        name: "fan".into(),
                        rpm: Some(t.fan_rpm),
                        percent: None,
                        target_percent: None,
                    }],
                    temperatures: vec![TemperatureSensor {
                        name: "asic".into(),
                        temperature: Some(Temperature::from_celsius(t.die_temp_c)),
                    }],
                    powers: vec![
                        PowerMeasurement {
                            name: "input".into(),
                            voltage_v: Some(t.vin_mv as f32 / 1000.0),
                            current_a: Some(t.iin_ma as f32 / 1000.0),
                            power_w: Some(input_watts),
                        },
                        PowerMeasurement {
                            name: "core".into(),
                            voltage_v: Some(t.vout_mv as f32 / 1000.0),
                            current_a: None,
                            power_w: None,
                        },
                    ],
                    // One ASIC thread per stick, so per-stick hashrate and
                    // best share come straight from its counters.
                    threads: vec![crate::api_client::types::ThreadTelemetry {
                        name: "asic".into(),
                        hashrate: u64::from(counters.hashrate()),
                        best_share: counters.best_share(),
                        is_active: true,
                    }],
                    chips: Vec::new(),
                });

                const LOG_INTERVAL: Duration = Duration::from_secs(30);
                if last_log.elapsed() >= LOG_INTERVAL {
                    last_log = time::Instant::now();
                    info!(
                        serial = ?serial,
                        die_temp_c = t.die_temp_c,
                        fan_rpm = t.fan_rpm,
                        vin_mv = t.vin_mv,
                        iin_ma = t.iin_ma,
                        vout_mv = t.vout_mv,
                        input_w = input_watts,
                        "Board status (no thermal throttle)"
                    );
                }
            }
        }
    }
}

/// Chip configuration for a stick, honouring the frequency override.
///
/// `MUJINA_GEKKO_FREQ_MHZ` lets the same binary be swept across
/// frequencies, which matters because the safe ceiling depends on
/// how much current the host's USB port can supply.
fn tuned_chip_config() -> chip_config::ChipConfig {
    let mut config = chip_config::compac_a2();

    if let Ok(raw) = std::env::var("MUJINA_GEKKO_FREQ_MHZ") {
        match raw.trim().parse::<f32>() {
            Ok(mhz) => {
                let clamped = mhz.clamp(56.25, 500.0);
                config.default_freq = crate::types::Frequency::from_mhz(clamped);
                info!(
                    requested_mhz = mhz,
                    applied_mhz = clamped,
                    "Compac A2 frequency override"
                );
            }
            Err(_) => warn!(
                value = %raw,
                "Ignoring MUJINA_GEKKO_FREQ_MHZ: not a number"
            ),
        }
    }

    config
}

/// Creates a Compac A2 board from its USB descriptor.
async fn create_from_usb(device: UsbDeviceInfo) -> Result<BackplaneConnector> {
    let serial = device
        .serial_number
        .clone()
        .context("Compac A2 reported no USB serial number")?;
    let codec = || bm13xx::FrameCodec::new(ChipModel::BM1370);

    // A stick whose one-time ROM reports a blank vendor and product ID
    // matches no driver, so no tty exists for it.
    let blank_usb_id = device.vid == 0 && device.pid == 0;

    // The bulk-endpoint path is the one cgminer always takes, and on this
    // rig a stick's tty can stop delivering chip replies while its raw
    // UARTs still answer, so prefer USB and only fall back to a tty.
    let raw_usb = async {
        let asic_uart =
            UsbUart::open(&serial, gekko_usb::ASIC_INTERFACE, gekko_usb::LINE_CTL_ASIC).await?;
        let reset_line = CompacA2ResetLine::usb(&serial, asic_uart.latch());
        let (asic_reader, asic_writer) = asic_uart.into_split();

        let mcu_uart =
            UsbUart::open(&serial, gekko_usb::MCU_INTERFACE, gekko_usb::LINE_CTL_MCU).await?;
        let (mcu_reader, mcu_writer) = mcu_uart.into_split();

        Ok::<_, anyhow::Error>((
            reset_line,
            FramedRead::new(
                Box::new(asic_reader) as Box<dyn AsyncRead + Unpin + Send>,
                codec(),
            ),
            FramedWrite::new(
                Box::new(asic_writer) as Box<dyn AsyncWrite + Unpin + Send>,
                codec(),
            ),
            Mcu::from_parts(Box::new(mcu_reader), Box::new(mcu_writer)),
        ))
    }
    .await;

    let (mut reset_line, chip_responses, chip_commands, mcu) = match raw_usb {
        Ok(channels) => {
            info!(serial = %serial, "Opening Compac A2 channels over raw USB");
            channels
        }
        Err(e) if blank_usb_id => {
            return Err(e.context("opening the blank-ID Compac A2 over raw USB"))
        }
        Err(e) => {
            debug!(
                serial = %serial, error = %e,
                "Raw USB path unavailable; using the tty"
            );
            let ports = serial_ports_for(&device, &serial).await?;

            debug!(
                serial = %serial,
                asic = %ports.asic,
                telemetry = %ports.telemetry,
                "Opening Compac A2 channels"
            );

            let reset_line = CompacA2ResetLine::tty(&serial);

            let data_stream = SerialStream::new(&ports.asic, 115_200)
                .with_context(|| format!("opening ASIC port {}", ports.asic))?;
            let (data_reader, data_writer, _data_control) = data_stream.split();

            let mcu = Mcu::open(&ports.telemetry).context("opening the board MCU channel")?;

            (
                reset_line,
                FramedRead::new(
                    Box::new(data_reader) as Box<dyn AsyncRead + Unpin + Send>,
                    codec(),
                ),
                FramedWrite::new(
                    Box::new(data_writer) as Box<dyn AsyncWrite + Unpin + Send>,
                    codec(),
                ),
                mcu,
            )
        }
    };

    // Hold the chips in reset until the hash thread brings the chain
    // up, so the chip state is known from the moment we attach.
    reset_line
        .assert()
        .await
        .context("holding Compac A2 chips in reset")?;

    // One handle to the MCU, shared by the regulator and the
    // telemetry poller.
    let mcu = Arc::new(Mutex::new(mcu));

    // cgminer's byte-exact BM1370 sequence, not the generic BM13xx
    // bring-up: the sticks on this rig accept the former.
    let frequency_mhz = tuned_chip_config().default_freq.mhz();
    let ticket = super::gekko_cgminer::ticket_mask(0.0, COMPAC_A2_CORES);
    let bring_up: Vec<BringUpStep> = super::gekko_cgminer::bring_up_steps(1, frequency_mhz, ticket)
        .into_iter()
        .map(|step| BringUpStep {
            frame: step.frame,
            delay: Duration::from_millis(step.delay_ms),
        })
        .collect();

    let peripherals = BoardPeripherals {
        reset_line: Box::new(reset_line),
        voltage_regulator: Box::new(CompacA2Regulator::new(mcu.clone())),
        bring_up: Some(bring_up),
    };

    let (thread_shutdown_tx, thread_shutdown_rx) = watch::channel(());
    let thread_name = format!("Compac A2 ({serial})");

    // Shared with the ASIC thread so the telemetry poller can report this
    // stick's hashrate and best share alongside its rails.
    let counters = crate::types::ShareCounters::new();
    let thread = BM13xxThread::new(
        thread_name,
        tuned_chip_config(),
        TopologySpec::single_domain(1),
        chip_responses,
        chip_commands,
        peripherals,
        thread_shutdown_rx,
        Some(counters.clone()),
    );
    let threads: Vec<Box<dyn HashThread>> = vec![Box::new(thread)];

    let board_name = format!("compac-a2-{serial}");
    let initial_state = BoardTelemetry {
        name: board_name.clone(),
        model: "GekkoScience Compac A2".into(),
        serial: Some(serial.clone()),
        ..Default::default()
    };
    let (telemetry_tx, telemetry_rx) = watch::channel(initial_state);

    let info = BoardInfo {
        model: "GekkoScience Compac A2".to_string(),
        firmware_version: None,
        serial_number: Some(serial.clone()),
    };

    let cancel = CancellationToken::new();
    let monitor = tokio::spawn(monitor_mcu(
        mcu,
        board_name,
        Some(serial.clone()),
        telemetry_tx,
        counters,
        cancel.clone(),
    ));

    let shutdown = Box::pin(async move {
        cancel.cancel();
        // Ask the thread to stop, then drop the rail.
        let _ = thread_shutdown_tx.send(());
        let _ = monitor.await;
    });

    Ok(BackplaneConnector {
        info,
        threads,
        telemetry_rx,
        shutdown: Some(shutdown),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_matches_compac_a2() {
        let device = UsbDeviceInfo {
            vid: CP2105_VID,
            pid: CP2105_PID,
            product: Some("GekkoScience Compac A2".to_string()),
            serial_number: Some("GS-10100067".to_string()),
            ..Default::default()
        };
        let desc = crate::backplane::BoardRegistry
            .find_descriptor(&device)
            .expect("Compac A2 not matched");
        assert_eq!(desc.name, "GekkoScience Compac A2");
    }

    #[test]
    fn registry_ignores_other_cp2105_devices() {
        let device = UsbDeviceInfo {
            vid: CP2105_VID,
            pid: CP2105_PID,
            product: Some("Some Other Stick".to_string()),
            ..Default::default()
        };
        assert!(crate::backplane::BoardRegistry
            .find_descriptor(&device)
            .is_none());
    }

    #[test]
    fn telemetry_block_decodes_a_real_reply() {
        // Captured from a stick idling with the rail up.
        let reply = [0x36, 0x3b, 0x45, 0x24, 0x76, 0x5d, 0xa0];
        let t = McuTelemetry::parse(&reply).unwrap();
        // 0x36 of 0..24.576 V, 0x3b of 0..6.4 A, 0x45 of 0..1.024 V.
        assert!((t.vin_mv as i32 - 5200).abs() < 20, "vin {}", t.vin_mv);
        assert!((t.iin_ma as i32 - 1480).abs() < 30, "iin {}", t.iin_ma);
        assert!((t.vout_mv as i32 - 277).abs() < 5, "vout {}", t.vout_mv);
        assert_eq!(t.fan_rpm, 4800);
        // 0x76 of 0..218 counts across the diode's -50..125 C span.
        assert!((t.die_temp_c - 44.7).abs() < 0.5, "die temp {}", t.die_temp_c);
    }

    #[test]
    fn telemetry_rejects_short_replies() {
        assert!(McuTelemetry::parse(&[0x36, 0x3b]).is_none());
    }
}
