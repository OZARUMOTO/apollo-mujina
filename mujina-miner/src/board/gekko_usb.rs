//! CP2105 UARTs straight off USB, for Compac A2 sticks with no tty.
//!
//! A CP2105 whose one-time ROM reports `idVendor = idProduct = 0` matches
//! no driver, so macOS never publishes a `/dev` node for its two UARTs.
//! The chip's UARTs still work: they are reachable over the bulk
//! endpoints once the UART is enabled. cgminer has always driven the
//! Compac A2 this way, which is why such a stick needs no help there.
//!
//! This module does the same, so the miner opens the stick directly and
//! nothing has to own the endpoints on its behalf.
//!
//! Channel layout, from cgminer's `driver-gekko.c`:
//!
//! * interface 0 carries the BM1370 UART at 115200, 8 data bits and
//!   **mark** parity,
//! * interface 1 carries the board MCU at 115200, 8N1,
//! * the ASIC reset line and regulator enable are the CP2105's GPIO
//!   latch, written with a vendor request on interface 0.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context as _, Result};
use nusb::descriptors::TransferType;
use nusb::io::{EndpointRead, EndpointWrite};
use nusb::transfer::{Bulk, ControlOut, ControlType, In, Out, Recipient};
use nusb::{Device, Interface};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::tracing::prelude::*;

/// USB interface carrying the BM1370 UART (the tty ending in `0`).
pub const ASIC_INTERFACE: u8 = 0;

/// USB interface carrying the board MCU UART (the tty ending in `1`).
pub const MCU_INTERFACE: u8 = 1;

/// Both CP2105 UARTs run at 115200 and stay there.
pub const UART_BAUD: u32 = 115_200;

/// 8 data bits with mark parity: what cgminer writes to the ASIC channel.
pub const LINE_CTL_ASIC: u16 = 0x0800 | 0x0030;

/// 8 data bits, no parity, one stop bit: the MCU's ASCII channel.
pub const LINE_CTL_MCU: u16 = 0x0800;

/* CP210x requests, from cgminer's `usbutils.h` (Silicon Labs AN571). */
const CP210X_IFC_ENABLE: u8 = 0x00;
const CP210X_SET_MHS: u8 = 0x07;
const CP210X_SET_LINE_CTL: u8 = 0x03;
const CP210X_SET_BAUD: u8 = 0x1e;
const CP210X_VENDOR_SPECIFIC: u8 = 0xff;
const CP210X_WRITE_LATCH: u16 = 0x37e1;
const CP210X_VALUE_UART_ENABLE: u16 = 0x0001;
const CP210X_VALUE_DATA: u16 = 0x0101;

/// GPIO mask for the latch lines the board uses.
const LATCH_MASK: u8 = 0x07;

/// All three latch lines high: ASIC held in reset, core rail off.
pub const LATCH_HOLD: u8 = 0x07;

/// All three lines low: ASIC out of reset, core rail enabled.
pub const LATCH_RUN: u8 = 0x00;

const TRANSFER_SIZE: usize = 4096;
const CONTROL_TIMEOUT: Duration = Duration::from_millis(500);

/// Everything that must outlive the two endpoint halves.
struct Handle {
    device: Device,
    /// Held for as long as either half lives, so the interface stays
    /// claimed and the UART stays configured.
    _interface: Interface,
}

/// One CP2105 UART addressed through its bulk endpoints.
pub struct UsbUart {
    handle: Arc<Handle>,
    reader: EndpointRead<Bulk>,
    writer: EndpointWrite<Bulk>,
}

/// Read half of a [`UsbUart`].
pub struct UsbReader {
    reader: EndpointRead<Bulk>,
    _handle: Arc<Handle>,
}

/// Write half of a [`UsbUart`].
pub struct UsbWriter {
    writer: EndpointWrite<Bulk>,
    _handle: Arc<Handle>,
}

/// Writes the CP2105 GPIO latch after the UART has been split.
///
/// The reset line is asserted at attach and released when the hash
/// thread brings the chain up, so this has to outlive [`UsbUart::into_split`].
#[derive(Clone)]
pub struct LatchHandle {
    device: Device,
}

impl UsbUart {
    /// Opens one CP2105 UART of the stick with `serial`.
    ///
    /// `line_control` is the CP210x `SET_LINE_CTL` word; see
    /// [`LINE_CTL_ASIC`] and [`LINE_CTL_MCU`].
    pub async fn open(serial: &str, interface_number: u8, line_control: u16) -> Result<Self> {
        let device = find_device(serial).await?;

        let interface = device
            .claim_interface(interface_number)
            .await
            .with_context(|| format!("claiming CP2105 interface {interface_number} of {serial}"))?;

        let (ep_in, ep_out) = bulk_endpoints(&interface)?;
        configure_uart(&device, interface_number, line_control).await?;

        let reader = EndpointRead::new(
            interface
                .endpoint::<Bulk, In>(ep_in)
                .context("opening the bulk IN endpoint")?,
            TRANSFER_SIZE,
        );
        let writer = EndpointWrite::new(
            interface
                .endpoint::<Bulk, Out>(ep_out)
                .context("opening the bulk OUT endpoint")?,
            TRANSFER_SIZE,
        );

        debug!(
            serial = %serial,
            interface = interface_number,
            ep_in = %format!("0x{ep_in:02x}"),
            ep_out = %format!("0x{ep_out:02x}"),
            baud = UART_BAUD,
            line_control = %format!("0x{line_control:04x}"),
            "CP2105 UART opened over USB"
        );

        Ok(Self {
            handle: Arc::new(Handle {
                device,
                _interface: interface,
            }),
            reader,
            writer,
        })
    }

    /// Returns a handle that can pulse the stick's GPIO latch.
    pub fn latch(&self) -> LatchHandle {
        LatchHandle {
            device: self.handle.device.clone(),
        }
    }

    /// Separates the two directions so each can be framed on its own.
    pub fn into_split(self) -> (UsbReader, UsbWriter) {
        (
            UsbReader {
                reader: self.reader,
                _handle: self.handle.clone(),
            },
            UsbWriter {
                writer: self.writer,
                _handle: self.handle,
            },
        )
    }
}

impl LatchHandle {
    /// Drives the latch mask to `state`; all high holds the chips in
    /// reset with the core rail off.
    pub async fn set(&self, state: u8) -> Result<()> {
        let payload = [LATCH_MASK, state];
        self.device
            .control_out(
                ControlOut {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Interface,
                    request: CP210X_VENDOR_SPECIFIC,
                    value: CP210X_WRITE_LATCH,
                    index: ASIC_INTERFACE as u16,
                    data: &payload,
                },
                CONTROL_TIMEOUT,
            )
            .await
            .map_err(|e| anyhow!("CP2105 latch write failed: {e}"))?;
        Ok(())
    }
}

impl AsyncRead for UsbReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.reader).poll_read(cx, buf)
    }
}

impl AsyncWrite for UsbWriter {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.writer).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.writer).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.writer).poll_shutdown(cx)
    }
}

/// Finds the stick on the bus by its USB serial.
///
/// A blank-ID CP2105 still reports the serial burnt into its ROM, and
/// that is the only string that survives when the vendor and product
/// IDs are zero.
async fn find_device(serial: &str) -> Result<Device> {
    let devices = nusb::list_devices().await.context("listing USB devices")?;

    let info = devices
        .into_iter()
        .find(|d| d.serial_number() == Some(serial))
        .with_context(|| format!("stick {serial} is not on the USB bus"))?;

    info.open()
        .await
        .with_context(|| format!("opening {serial}"))
}

/// Returns the first bulk IN and OUT endpoint addresses of an interface.
fn bulk_endpoints(interface: &Interface) -> Result<(u8, u8)> {
    let descriptor = interface
        .descriptor()
        .context("interface has no active descriptor")?;

    let mut input = None;
    let mut output = None;

    for endpoint in descriptor.endpoints() {
        if endpoint.transfer_type() != TransferType::Bulk {
            continue;
        }
        let address = endpoint.address();
        if address & 0x80 != 0 {
            input.get_or_insert(address);
        } else {
            output.get_or_insert(address);
        }
    }

    match (input, output) {
        (Some(input), Some(output)) => Ok((input, output)),
        _ => bail!("interface has no bulk endpoint pair"),
    }
}

/// Enables the UART and programs baud rate, line coding and modem lines.
///
/// The order matches cgminer: enable, DTR/RTS, baud, then line control.
async fn configure_uart(device: &Device, interface: u8, line_control: u16) -> Result<()> {
    let baud = UART_BAUD.to_le_bytes();

    vendor_request(
        device,
        CP210X_IFC_ENABLE,
        CP210X_VALUE_UART_ENABLE,
        interface,
        &[],
    )
    .await
    .context("enabling the CP2105 UART")?;

    vendor_request(device, CP210X_SET_MHS, CP210X_VALUE_DATA, interface, &[])
        .await
        .context("raising the CP2105 modem lines")?;

    vendor_request(device, CP210X_SET_BAUD, 0, interface, &baud)
        .await
        .context("setting the CP2105 baud rate")?;

    vendor_request(device, CP210X_SET_LINE_CTL, line_control, interface, &[])
        .await
        .context("setting the CP2105 line coding")?;

    Ok(())
}

async fn vendor_request(
    device: &Device,
    request: u8,
    value: u16,
    index: u8,
    data: &[u8],
) -> Result<()> {
    device
        .control_out(
            ControlOut {
                control_type: ControlType::Vendor,
                recipient: Recipient::Interface,
                request,
                value,
                index: index as u16,
                data,
            },
            CONTROL_TIMEOUT,
        )
        .await
        .map(|_| ())
        .map_err(|e| anyhow!("CP210x request 0x{request:02x} on interface {index}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

    /// Discards bytes already queued on a channel.
    async fn drain<R: AsyncRead + Unpin>(reader: &mut R) {
        let mut scratch = [0u8; 32];
        for _ in 0..8 {
            match tokio::time::timeout(Duration::from_millis(5), reader.read(&mut scratch)).await {
                Ok(Ok(0)) | Err(_) | Ok(Err(_)) => break,
                Ok(Ok(_)) => continue,
            }
        }
    }

    /// Sends one two-byte MCU command and returns its single-byte reply.
    async fn mcu_command<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        reader: &mut R,
        writer: &mut W,
        command: [u8; 2],
    ) -> u8 {
        drain(reader).await;
        writer
            .write_all(&command)
            .await
            .expect("writing MCU command");
        writer.flush().await.ok();

        let mut reply = [0u8; 1];
        tokio::time::timeout(Duration::from_millis(1_000), reader.read_exact(&mut reply))
            .await
            .unwrap_or_else(|_| panic!("no MCU answer to {command:?}"))
            .expect("reading the MCU reply");
        reply[0]
    }

    /// Reads the MCU's seven-byte telemetry block.
    async fn mcu_telemetry<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
        reader: &mut R,
        writer: &mut W,
    ) -> [u8; 7] {
        drain(reader).await;
        writer.write_all(b"G.").await.expect("asking for telemetry");
        writer.flush().await.ok();

        let mut reply = [0u8; 7];
        tokio::time::timeout(Duration::from_millis(1_000), reader.read_exact(&mut reply))
            .await
            .expect("no telemetry reply")
            .expect("reading telemetry");
        reply
    }

    #[test]
    fn baud_word_is_little_endian() {
        // CP210x takes the rate as a 32-bit little-endian word.
        assert_eq!(UART_BAUD.to_le_bytes(), [0x00, 0xc2, 0x01, 0x00]);
    }

    #[test]
    fn asic_line_coding_matches_cgminer() {
        // 8 data bits, mark parity, one stop bit.
        assert_eq!(LINE_CTL_ASIC & 0x0f00, 0x0800);
        assert_eq!(LINE_CTL_ASIC & 0x00f0, 0x0030);
    }

    /// Hardware check: brings a real stick up over USB only — MCU rail
    /// on, latch released, ping the chain — and requires an answer. A
    /// blank-ID stick has no tty, so a reply here is proof the raw-USB
    /// path needs nothing bridging it.
    ///
    /// ```text
    /// MUJINA_GEKKO_TEST_SERIAL=<serial> \
    ///     cargo test --lib -- --ignored --nocapture usb_stick
    /// ```
    #[tokio::test]
    #[ignore = "needs a stick on the USB bus"]
    async fn usb_stick_answers_a_ping() {
        let serial = std::env::var("MUJINA_GEKKO_TEST_SERIAL")
            .expect("set MUJINA_GEKKO_TEST_SERIAL to the stick's USB serial");

        // ASIC channel first, with the chips held in reset.
        let asic_uart = UsbUart::open(&serial, ASIC_INTERFACE, LINE_CTL_ASIC)
            .await
            .expect("opening the ASIC UART over USB");
        let latch = asic_uart.latch();
        let (mut reader, mut writer) = asic_uart.into_split();
        latch.set(LATCH_HOLD).await.expect("holding chips in reset");

        // The rail lives on the MCU channel. Set the set point and enable
        // the converter while the latch still holds the ASIC in reset.
        let mcu_uart = UsbUart::open(&serial, MCU_INTERFACE, LINE_CTL_MCU)
            .await
            .expect("opening the MCU UART over USB");
        let (mut mcu_reader, mut mcu_writer) = mcu_uart.into_split();

        // The latch lines also gate the regulator, so release it now.
        latch.set(LATCH_RUN).await.expect("releasing chip reset");

        // The converter can ack a set point and still sit below it, which
        // is why the board re-sends the pair; do the same here.
        let mut vout_mv = 0.0;
        for attempt in 1..=5 {
            mcu_command(&mut mcu_reader, &mut mcu_writer, [b'V', 54]).await;
            mcu_command(&mut mcu_reader, &mut mcu_writer, [b'B', b'O']).await;
            tokio::time::sleep(Duration::from_millis(200)).await;

            let telemetry = mcu_telemetry(&mut mcu_reader, &mut mcu_writer).await;
            vout_mv = telemetry[2] as f32 / 255.0 * 2.048 / 2.0 * 1000.0;
            println!("attempt {attempt}: {telemetry:02x?} core {vout_mv:.0} mV");
            if vout_mv > 200.0 {
                break;
            }
        }
        assert!(vout_mv > 200.0, "core rail is not up: {vout_mv:.0} mV");

        // cgminer's ping: {0x52, 0x05, 0x00, BM1370FREQ, 0x00}.
        let ping = crate::board::gekko_cgminer::encode(&[0x52, 0x05, 0x00, 0x08, 0x00]);
        writer
            .write_all(&ping)
            .await
            .expect("writing the ping frame");
        writer.flush().await.ok();

        let mut reply = [0u8; 64];
        let read = tokio::time::timeout(Duration::from_millis(1_000), reader.read(&mut reply))
            .await
            .expect("no reply to the ping within 1000 ms")
            .expect("reading the ping reply");

        assert!(read > 0, "the chain answered with zero bytes");
        println!("reply: {:02x?}", &reply[..read]);

        // cgminer puts the fan at 100%; check the MCU takes the command.
        let before = mcu_telemetry(&mut mcu_reader, &mut mcu_writer).await;
        println!("fan before: {before:02x?}");
        let ack = mcu_command(&mut mcu_reader, &mut mcu_writer, [b'F', 100]).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let sample = mcu_telemetry(&mut mcu_reader, &mut mcu_writer).await;
        let rpm = u32::from(sample[6]) * 30;
        println!("fan F100: reply={ack:#04x} {rpm} rpm");
        assert!(rpm > 5_000, "fan stayed at {rpm} rpm at 100%");

        // Leave the stick as we found it: chips in reset, rail and fan off.
        latch.set(LATCH_HOLD).await.expect("holding chips in reset");
        mcu_command(&mut mcu_reader, &mut mcu_writer, [b'B', b'-']).await;
        mcu_command(&mut mcu_reader, &mut mcu_writer, [b'F', 0]).await;
    }
}
