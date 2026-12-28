//! FutureBit Apollo BTC Gen 1 (USB Standard) board driver.
//!
//! The host does not drive the 44 ASICs directly. An STM32 on the USB CDC
//! port owns them and runs the hash loop: we send it a configuration and
//! Stratum jobs, and it hands back shares and board telemetry.
//! See [`msp`] for the packet formats and `docs/MSP_0xD166_SPEC.md`.

pub mod msp;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use async_trait::async_trait;
use bitcoin::block::Version;
use bitcoin::hashes::{Hash, sha256d};
use bitcoin::BlockHash;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::time::{self, Instant};

use crate::api_client::types::{
    BoardTelemetry, ChipTelemetry, Fan, PowerMeasurement, TemperatureSensor,
};
use crate::asic::hash_thread::{
    HashTask, HashThread, HashThreadCapabilities, HashThreadEvent, HashThreadStatus, Share,
};
use crate::board::{
    BackplaneConnector, BoardInfo,
    pattern::{BoardPattern, Match, StringMatch},
};
use crate::job_source::{Extranonce, MerkleRootKind};
use crate::tracing::prelude::*;
use crate::transport::{SerialReader, SerialStream, SerialWriter, UsbDeviceInfo};
use crate::types::{HashRate, Temperature};

inventory::submit! {
    crate::board::BoardDescriptor {
        pattern: BoardPattern {
            vid: Match::Specific(msp::USB_VID),
            pid: Match::Specific(msp::USB_PID),
            bcd_device: Match::Any,
            manufacturer: Match::Any,
            // The STM32 CDC product string contains "SLV".
            product: Match::Specific(StringMatch::Contains("SLV")),
            serial_pattern: Match::Any,
        },
        name: "Apollo BTC Gen 1",
        create_fn: |device| Box::pin(create_from_usb(device)),
    }
}

const BOARD_MODEL: &str = "Apollo BTC Gen 1";
const SYNC_TIMEOUT: Duration = Duration::from_millis(4_000);
const CHUNK_TIMEOUT: Duration = Duration::from_millis(500);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const STATUS_INTERVAL: Duration = Duration::from_secs(5);

/// Opens the board over USB CDC and hands it to the backplane.
async fn create_from_usb(device: UsbDeviceInfo) -> Result<BackplaneConnector> {
    let ports = device.get_serial_ports(1).await?;
    let path = ports[0].clone();
    let stream = SerialStream::new(&path, msp::BAUD)
        .with_context(|| format!("opening {path} at {} baud", msp::BAUD))?;
    let (reader, writer, _control) = stream.split();

    let serial = device.serial_number.clone().unwrap_or_else(|| "unknown".into());
    let board_name = format!("apollo-gen1-{serial}");
    let initial_state = BoardTelemetry {
        name: board_name.clone(),
        model: BOARD_MODEL.into(),
        serial: Some(serial.clone()),
        ..Default::default()
    };
    let (telemetry_tx, telemetry_rx) = watch::channel(initial_state);

    let info = BoardInfo {
        model: BOARD_MODEL.to_string(),
        firmware_version: Some("MSP 0xD166".to_string()),
        serial_number: device.serial_number.clone(),
    };

    let thread = ApolloGen1Thread::new(
        format!("Apollo BTC Gen 1 ({serial})"),
        path.clone(),
        reader,
        writer,
        telemetry_tx,
        board_name,
        device.serial_number.clone(),
    );

    debug!(path = %path, serial = ?device.serial_number, "Apollo Gen 1 attached");

    Ok(BackplaneConnector {
        info,
        threads: vec![Box::new(thread)],
        telemetry_rx,
        shutdown: None,
    })
}

/// Scheduler-facing worker that owns the STM32 link.
pub struct ApolloGen1Thread {
    name: String,
    capabilities: HashThreadCapabilities,
    path: String,
    reader: Option<SerialReader>,
    writer: Option<SerialWriter>,
    event_tx: mpsc::Sender<HashThreadEvent>,
    event_rx: Option<mpsc::Receiver<HashThreadEvent>>,
    telemetry_tx: watch::Sender<BoardTelemetry>,
    board_name: String,
    board_serial: Option<String>,
    task_tx: Option<watch::Sender<Option<HashTask>>>,
    task_rx: Option<watch::Receiver<Option<HashTask>>>,
    current: Option<HashTask>,
    status: Arc<Mutex<HashThreadStatus>>,
    worker: Option<tokio::task::JoinHandle<()>>,
}

impl ApolloGen1Thread {
    fn new(
        name: String,
        path: String,
        reader: SerialReader,
        writer: SerialWriter,
        telemetry_tx: watch::Sender<BoardTelemetry>,
        board_name: String,
        board_serial: Option<String>,
    ) -> Self {
        let (event_tx, event_rx) = mpsc::channel(64);
        Self {
            name,
            capabilities: HashThreadCapabilities::default(),
            path,
            reader: Some(reader),
            writer: Some(writer),
            event_tx,
            event_rx: Some(event_rx),
            telemetry_tx,
            board_name,
            board_serial,
            task_tx: None,
            task_rx: None,
            current: None,
            status: Arc::new(Mutex::new(HashThreadStatus::default())),
            worker: None,
        }
    }
}

#[async_trait]
impl HashThread for ApolloGen1Thread {
    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> &HashThreadCapabilities {
        &self.capabilities
    }

    async fn configure(&mut self) -> Result<()> {
        let reader = self.reader.take().context("board already configured")?;
        let writer = self.writer.take().context("board already configured")?;

        let (task_tx, task_rx) = watch::channel(None);
        self.task_tx = Some(task_tx);
        self.task_rx = Some(task_rx.clone());
        // Start from the saved/runtime settings when the daemon installed a
        // store, so the first frame does not look like a clock change.
        let mut config = msp::Config::from_env();
        if let Some(store) = crate::settings::global() {
            apply_apollo_settings(&mut config, &store.get().apollo);
        }
        self.worker = Some(tokio::spawn(run_worker(Worker {
            reader: Some(reader),
            writer: Some(writer),
            path: self.path.clone(),
            task_rx,
            event_tx: self.event_tx.clone(),
            telemetry_tx: self.telemetry_tx.clone(),
            status: self.status.clone(),
            board_name: self.board_name.clone(),
            board_serial: self.board_serial.clone(),
            config,
            settings_rx: crate::settings::global().map(|s| s.subscribe()),
            prev_slots: vec![0u8; msp::SOLUTIONS_LEN],
            chip_stats: Vec::new(),
            prev_chip_stats: Vec::new(),
            prev_chip_stats_at: None,
            chip_hashrates: Vec::new(),
            last_slave_info: None,
        })));

        self.event_tx
            .send(HashThreadEvent::ExpectedHashRate(HashRate::from_gigahashes(
                240.0,
            )))
            .await
            .map_err(|_| anyhow!("event channel closed"))?;
        Ok(())
    }

    async fn update_task(&mut self, new_task: HashTask) -> Result<Option<HashTask>> {
        let previous = self.current.replace(new_task.clone());
        self.task_tx
            .as_ref()
            .context("thread not configured")?
            .send_replace(Some(new_task));
        Ok(previous)
    }

    async fn replace_task(&mut self, new_task: HashTask) -> Result<Option<HashTask>> {
        let previous = self.current.replace(new_task.clone());
        self.task_tx
            .as_ref()
            .context("thread not configured")?
            .send_replace(Some(new_task));
        Ok(previous)
    }

    async fn go_idle(&mut self) -> Result<Option<HashTask>> {
        let previous = self.current.take();
        if let Some(tx) = &self.task_tx {
            tx.send_replace(None);
        }
        Ok(previous)
    }

    fn take_event_receiver(&mut self) -> Option<mpsc::Receiver<HashThreadEvent>> {
        self.event_rx.take()
    }

    fn status(&self) -> HashThreadStatus {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

impl Drop for ApolloGen1Thread {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
    }
}

/// State owned by the background exchange loop.
struct Worker {
    reader: Option<SerialReader>,
    writer: Option<SerialWriter>,
    path: String,
    task_rx: watch::Receiver<Option<HashTask>>,
    event_tx: mpsc::Sender<HashThreadEvent>,
    telemetry_tx: watch::Sender<BoardTelemetry>,
    status: Arc<Mutex<HashThreadStatus>>,
    board_name: String,
    board_serial: Option<String>,
    config: msp::Config,
    /// Runtime settings changes from the API (OZ-OS settings panel).
    settings_rx: Option<watch::Receiver<crate::settings::Settings>>,
    /// Previous `0x0023` payload, to detect which ring slots changed.
    prev_slots: Vec<u8>,
    /// Latest per-ASIC telemetry from `0x0028` messages.
    chip_stats: Vec<ChipTelemetry>,
    /// Previous raw chip counters, for per-chip hashrate deltas.
    prev_chip_stats: Vec<msp::ChipStat>,
    prev_chip_stats_at: Option<Instant>,
    /// Smoothed per-chip hashrate estimate, in H/s.
    chip_hashrates: Vec<f64>,
    /// Latest `0x0021` board status, kept so telemetry can be rebuilt.
    last_slave_info: Option<msp::SlaveInfo>,
}

/// One job handed to the slave, kept to verify the shares it returns.
struct ActiveJob {
    job_id: u32,
    template: Arc<crate::job_source::JobTemplate>,
    en2_size: usize,
}

async fn run_worker(mut w: Worker) {
    let start = Instant::now();
    let mut next_job_id: u32 = 100;
    let mut active: Option<ActiveJob> = None;
    let mut last_key: Option<(String, String, u32)> = None;
    let mut last_payload: Option<[u8; msp::JOB_LEN]> = None;
    let mut last_status = Instant::now();
    let mut exchanges: u64 = 0;

    // The stock miner writes its first sync prefix about 0.5 s after opening
    // the port. Retries keep the same fd open: closing the port drops DTR and
    // reboots the STM32, so a close/open loop never lets it finish booting.
    time::sleep(Duration::from_millis(500)).await;

    loop {
        // Wait for work, or poll while idle.
        if w.task_rx.borrow_and_update().is_none() {
            let _ = time::timeout(POLL_INTERVAL, w.task_rx.changed()).await;
            continue;
        }
        let Some(task) = w.task_rx.borrow().clone() else {
            continue;
        };

        let Some(en) = task.extranonce else {
            warn!("Apollo Gen 1 needs an extranonce; skipping job");
            time::sleep(POLL_INTERVAL).await;
            continue;
        };

        let key = (task.template.id.clone(), en.to_string(), task.ntime);
        if last_key.as_ref() != Some(&key) {
            match build_job(&task, &en, next_job_id).and_then(|j| {
                let size = j.en2_size as usize;
                Ok((size, j.encode()?))
            }) {
                Ok((size, payload)) => {
                    debug!(job_id = next_job_id, ntime = task.ntime, "Apollo Gen 1 new job");
                    if let MerkleRootKind::Computed(t) = &task.template.merkle_root {
                        debug!(
                            id = %task.template.id,
                            prev = %hex::encode(task.template.prev_blockhash.as_byte_array()),
                            bits = %format!("{:x}", task.template.bits.to_consensus()),
                            base_version = %format!("{:08x}", task.template.version.base().to_consensus()),
                            time = task.template.time,
                            ntime = task.ntime,
                            target = %task.share_target,
                            cbp = %hex::encode(&t.coinbase_prefix),
                            enp = %hex::encode(&t.extranonce_prefix),
                            enr = t.extranonce_range.width(),
                            suf = %hex::encode(&t.coinbase_suffix),
                            branches = ?t.merkle_branches.iter().map(|b| hex::encode(b.as_byte_array())).collect::<Vec<_>>(),
                            "Apollo Gen 1 job template"
                        );
                    }
                    active = Some(ActiveJob {
                        job_id: next_job_id,
                        template: task.template.clone(),
                        en2_size: size,
                    });
                    last_key = Some(key);
                    last_payload = Some(payload);
                    next_job_id = next_job_id.wrapping_add(1).max(100);
                }
                Err(e) => {
                    error!(error = %e, "Apollo Gen 1 job build failed");
                    time::sleep(POLL_INTERVAL).await;
                    continue;
                }
            }
        }

        let Some(payload) = &last_payload else {
            time::sleep(POLL_INTERVAL).await;
            continue;
        };

        // Apply the latest tuning settings before every frame, so a change
        // from OZ-OS reaches the board without a restart.
        if let Some(rx) = &mut w.settings_rx {
            let apollo = rx.borrow_and_update().apollo.clone();
            let clock_changed = apollo.osc != w.config.osc || apollo.ocp != w.config.ocp;
            apply_apollo_settings(&mut w.config, &apollo);
            if clock_changed && w.reader.is_some() {
                // The STM32 takes the static oscillator and current limit
                // when it boots. Close the tty so DTR drops and it reboots
                // with the new values in the first config frame.
                info!(
                    osc = apollo.osc,
                    ocp = apollo.ocp,
                    "Apollo Gen 1 clock changed; restarting board link"
                );
                w.reader.take();
                w.writer.take();
                // Keep prev_slots: if the board keeps its share ring across
                // the reboot, clearing it would re-submit old shares and the
                // pool would reject them as duplicates.
                w.prev_chip_stats.clear();
                w.prev_chip_stats_at = None;
                w.chip_hashrates.clear();
                time::sleep(Duration::from_millis(500)).await;
            }
        }
        w.config.uptime_ms = start.elapsed().as_millis() as u32;
        let _ = task.template.share_target;
        // The stock miner sends 2 in this field even when the job's share
        // difficulty is much larger, so keep the same value.
        w.config.difficulty = 2;
        let cfg = w.config.encode();

        // The stock miner sends CONFIG and JOB in every frame, and starts
        // the next exchange right after the previous one completes.
        let _ = exchanges;
        let tx = msp::encode_frame(&[(msp::MSG_CONFIG, &cfg), (msp::MSG_JOB, payload)]);
        let tx = match tx {
            Ok(f) => f,
            Err(e) => {
                error!(error = %e, "Apollo Gen 1 frame encode failed");
                time::sleep(POLL_INTERVAL).await;
                continue;
            }
        };
        exchanges += 1;
        if exchanges <= 2 {
            debug!(frame = %hex::encode(&tx[..]), "Apollo Gen 1 tx frame");
        }

        // Reopen the tty after a clock change rebooted the board link.
        if w.reader.is_none() || w.writer.is_none() {
            match open_port(&w.path).await {
                Ok((reader, writer)) => {
                    w.reader = Some(reader);
                    w.writer = Some(writer);
                    time::sleep(Duration::from_millis(500)).await;
                }
                Err(e) => {
                    warn!(error = %e, "Apollo Gen 1 reopen failed; retrying");
                    time::sleep(Duration::from_millis(300)).await;
                    continue;
                }
            }
        }
        let exchanged = match (w.reader.as_mut(), w.writer.as_mut()) {
            (Some(reader), Some(writer)) => exchange(reader, writer, &tx).await,
            _ => Err(anyhow!("serial port not open")),
        };
        match exchanged {
            Ok(rx) => {
                let msgs = msp::parse_frame(&rx);
                handle_messages(&mut w, &msgs, active.as_ref(), &task).await;
            }
            Err(e) => {
                // Keep the port open while the STM32 boots; it answers the
                // sync prefix once it is ready. Closing here would reboot it.
                warn!(error = %e, "Apollo Gen 1 exchange failed; retrying");
                time::sleep(Duration::from_millis(300)).await;
            }
        }

        if last_status.elapsed() >= STATUS_INTERVAL {
            last_status = Instant::now();
            let snapshot = w.status.lock().map(|s| s.clone()).unwrap_or_default();
            let _ = w
                .event_tx
                .send(HashThreadEvent::StatusUpdate(snapshot))
                .await;
        }
    }
}

/// Copies runtime Apollo settings into the MSP config sent to the board.
fn apply_apollo_settings(cfg: &mut msp::Config, s: &crate::settings::ApolloSettings) {
    cfg.osc = s.osc.clamp(30, 60);
    cfg.ocp = s.ocp.clamp(1, 100);
    cfg.ao_mode = if s.ao_mode { 1 } else { 0 };
    let pwm = s.fan_pwm.min(100) as u32;
    cfg.fan_pwm_low = pwm;
    cfg.fan_pwm_high = pwm;
}

/// Opens the board's tty at the MSP baud rate and splits it.
async fn open_port(path: &str) -> Result<(SerialReader, SerialWriter)> {
    let stream = SerialStream::new(path, msp::BAUD)
        .with_context(|| format!("opening {path} at {} baud", msp::BAUD))?;
    let (reader, writer, _control) = stream.split();
    Ok((reader, writer))
}

/// Full-duplex 6144-byte SPI-over-USB exchange with the STM32.
async fn exchange(
    reader: &mut SerialReader,
    writer: &mut SerialWriter,
    tx: &[u8; msp::FRAME_LEN],
) -> Result<Vec<u8>> {
    // Throw away anything stale in the tty buffer first: after an interrupted
    // exchange the slave may still have a whole frame queued for us.
    let mut junk = [0u8; 256];
    while let Ok(Ok(n)) = time::timeout(Duration::from_millis(20), reader.read(&mut junk)).await {
        if n == 0 {
            break;
        }
    }

    // Every exchange starts with the sync prefix; the stock miner does the
    // same. The slave answers with the 4-byte ACK about 140 ms later.
    writer.write_all(&msp::SYNC_TX).await?;
    writer.flush().await?;
    // Scan for the ACK so a leftover frame cannot desync us.
    let deadline = Instant::now() + SYNC_TIMEOUT;
    let mut win = [0u8; 4];
    let mut got = 0usize;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("timeout waiting for sync ACK");
        }
        let mut b = [0u8; 1];
        time::timeout(remaining, reader.read_exact(&mut b))
            .await
            .map_err(|_| anyhow!("timeout waiting for sync ACK"))??;
        win[0] = win[1];
        win[1] = win[2];
        win[2] = win[3];
        win[3] = b[0];
        got += 1;
        if got >= 4 && win == msp::SYNC_RX {
            break;
        }
    }

    let mut rx = vec![0u8; msp::FRAME_LEN];
    let mut off = 0usize;
    while off < msp::FRAME_LEN {
        let n = msp::CHUNK_LEN.min(msp::FRAME_LEN - off);
        writer.write_all(&tx[off..off + n]).await?;
        writer.flush().await?;
        time::timeout(CHUNK_TIMEOUT, reader.read_exact(&mut rx[off..off + n]))
            .await
            .map_err(|_| anyhow!("timeout at chunk offset {off}"))??;
        off += n;
    }
    Ok(rx)
}

/// Turns one received frame into telemetry, shares and status updates.
async fn handle_messages(
    w: &mut Worker,
    msgs: &[msp::FrameMessage],
    active: Option<&ActiveJob>,
    task: &HashTask,
) {
    for msg in msgs {
        match msg.id {
            msp::MSG_SLAVE_INFO => match msp::SlaveInfo::parse(&msg.payload) {
                Ok(info) => {
                    w.last_slave_info = Some(info.clone());
                    let _ = w.telemetry_tx.send(board_telemetry(w));
                    if let Ok(mut st) = w.status.lock() {
                        st.temperature_c = Some(info.temperature_c as f32);
                        st.is_active = info.pwr_on;
                    }
                }
                Err(e) => warn!(error = %e, "bad Apollo Gen 1 slave info"),
            },
            msp::MSG_CHIP_STATS => {
                update_chip_stats(w, &msg.payload);
                if w.last_slave_info.is_some() {
                    let _ = w.telemetry_tx.send(board_telemetry(w));
                }
            },
            msp::MSG_SOLUTIONS => {
                let Some(active) = active else { continue };
                if w.prev_slots.len() != msp::SOLUTIONS_LEN {
                    w.prev_slots = vec![0u8; msp::SOLUTIONS_LEN];
                }
                // The board reports its own job id, so do not filter on it:
                // a solution for an old job simply fails the target check.
                for (i, raw, sol) in msp::parse_solution_slots(&msg.payload) {
                    let at = 0x08 + i * msp::SOLUTION_SLOT_LEN;
                    if w.prev_slots[at..at + msp::SOLUTION_SLOT_LEN] == raw {
                        continue;
                    }
                    w.prev_slots[at..at + msp::SOLUTION_SLOT_LEN].copy_from_slice(&raw);
                    match verify_share(&sol, active, task) {
                        Ok(Some(share)) => {
                            if let Ok(mut st) = w.status.lock() {
                                st.chip_shares_found += 1;
                            }
                            if task.share_tx.send(share).await.is_err() {
                                return;
                            }
                        }
                        Ok(None) => {}
                        Err(e) => warn!(error = %e, "Apollo Gen 1 share check failed"),
                    }
                }
            }
            _ => {}
        }
    }
}

/// Builds the API board snapshot from the last status and chip stats.
fn board_telemetry(w: &Worker) -> BoardTelemetry {
    let mut board = BoardTelemetry {
        name: w.board_name.clone(),
        model: BOARD_MODEL.into(),
        serial: w.board_serial.clone(),
        threads: Vec::new(),
        chips: w.chip_stats.clone(),
        ..Default::default()
    };
    let Some(info) = &w.last_slave_info else {
        return board;
    };
    let fan_pct = if w.config.fan_pwm_low == w.config.fan_pwm_high {
        Some(w.config.fan_pwm_high as u8)
    } else {
        None
    };
    board.fans = vec![Fan {
        name: "fan".into(),
        rpm: Some(info.fan_rpm),
        percent: fan_pct,
        target_percent: fan_pct,
    }];
    board.temperatures = vec![
        TemperatureSensor {
            name: "asic".into(),
            temperature: Some(Temperature::from_celsius(info.temperature_c as f32)),
        },
        TemperatureSensor {
            name: "asic1".into(),
            temperature: Some(Temperature::from_celsius(info.temperature1_c as f32)),
        },
    ];
    board.powers = vec![PowerMeasurement {
        name: "input".into(),
        voltage_v: Some(info.voltage_mv[0] as f32 / 1000.0),
        current_a: Some(info.current_ma[0] as f32 / 1000.0),
        power_w: Some(info.watts()),
    }];
    board
}

/// Turns one `0x0028` payload into per-chip telemetry with a smoothed
/// hashrate estimate from the solution counter delta. The board counts
/// solutions at difficulty 1 (as stock's chip table does), so each unit of
/// `sol` delta is 2^32 hashes.
fn update_chip_stats(w: &mut Worker, payload: &[u8]) {
    let stats = msp::parse_chip_stats(payload);
    if stats.is_empty() {
        return;
    }
    let now = Instant::now();
    let dt = w
        .prev_chip_stats_at
        .map(|t| now.duration_since(t).as_secs_f64())
        .unwrap_or(0.0);
    let mut chips = Vec::with_capacity(stats.len());
    let mut rates = Vec::with_capacity(stats.len());
    for (i, s) in stats.iter().enumerate() {
        let mut instant = 0.0f64;
        if dt > 0.0 {
            if let Some(prev) = w
                .prev_chip_stats
                .iter()
                .find(|p| p.chain == s.chain && p.index == s.index)
            {
                if s.sol >= prev.sol {
                    let delta = (s.sol - prev.sol) as f64;
                    instant = delta * 4_294_967_296.0 / dt;
                }
            }
        }
        let ema = match w.chip_hashrates.get(i) {
            Some(&old) if dt > 0.0 => 0.7 * old + 0.3 * instant,
            _ => instant,
        };
        rates.push(ema);
        chips.push(ChipTelemetry {
            chain: s.chain,
            index: s.index,
            osc: s.osc,
            reads: s.reads,
            sol: s.sol,
            err: s.err,
            jobs: s.jobs,
            js: s.js,
            jt: s.jt,
            rst: s.rst,
            se: s.se,
            jse: s.jse,
            rej: s.rej,
            pr: s.pr,
            ok: s.ok,
            hwe: s.hwe,
            hashrate: ema.max(0.0).round() as u64,
        });
    }
    w.chip_stats = chips;
    w.chip_hashrates = rates;
    w.prev_chip_stats = stats;
    w.prev_chip_stats_at = Some(now);
}

/// Builds the `0x0003` job from a scheduled task.
///
/// The slave rolls extranonce2 itself, so the tail omits those bytes and
/// `en2_offset` marks where they belong.
fn build_job(task: &HashTask, _extranonce: &Extranonce, job_id: u32) -> Result<msp::Job> {
    let template = &task.template;
    let (prefix, en_prefix, suffix, branches, en2_size) = match &template.merkle_root {
        MerkleRootKind::Computed(t) => (
            &t.coinbase_prefix,
            &t.extranonce_prefix,
            &t.coinbase_suffix,
            &t.merkle_branches,
            t.extranonce_range.width(),
        ),
        MerkleRootKind::Fixed(_) => bail!("Apollo Gen 1 needs a coinbase template"),
    };

    let head_len = prefix.len() + en_prefix.len();
    let blocks = head_len / 64;
    let mut head = Vec::with_capacity(head_len);
    head.extend_from_slice(prefix);
    head.extend_from_slice(en_prefix);

    let midstate = msp::sha256_midstate_le(&head[..blocks * 64])?;

    // The slave writes extranonce2 over the bytes at en2_offset inside the
    // tail rather than inserting them, so reserve zero placeholders there.
    let mut tail = Vec::new();
    tail.extend_from_slice(&head[blocks * 64..]);
    tail.resize(tail.len() + en2_size, 0);
    tail.extend_from_slice(suffix);

    Ok(msp::Job {
        difficulty: template.share_target.difficulty_float().max(1.0) as u32,
        job_id,
        // The STM32 hashes each 32-bit word of the previous block hash
        // byte-swapped, so the job must carry it in Stratum notify order
        // (which is what stock sends).
        prev_hash: swap_words(*template.prev_blockhash.as_byte_array()),
        cb_midstate_blocks: blocks as u8,
        cb_midstate: midstate,
        cb_tail: tail,
        en2_offset: (head_len % 64) as u8,
        en2_size: en2_size as u8,
        merkle_branches: branches.iter().map(|b| *b.as_byte_array()).collect(),
        version: template.version.base().to_consensus() as u32,
        nbits: template.bits.to_consensus(),
        ntime: task.ntime,
        clean_jobs: 0,
    })
}

/// Byte-swaps every 32-bit word of a 32-byte hash.
fn swap_words(mut hash: [u8; 32]) -> [u8; 32] {
    for word in hash.chunks_exact_mut(4) {
        word.reverse();
    }
    hash
}

/// Rebuilds the header for a reported solution and checks it meets the target.
///
/// Captured board solutions match this header exactly, and it is the same
/// header the pool validates: extranonce2 goes into the coinbase little-endian
/// at `en2_offset` (zero-filled to the full slot), the merkle root is
/// `sha256d(coinbase)` folded with the branches, version, ntime and nbits are
/// little-endian, and the nonce is `sol.nonce` written little-endian. The
/// board prints the nonce big-endian in its solution slot, so the share
/// carries the byte-swapped word that the pool's `mining.submit` expects.
fn verify_share(sol: &msp::Solution, job: &ActiveJob, task: &HashTask) -> Result<Option<Share>> {
    let template = &job.template;

    let n = job.en2_size.min(4);
    let mut en2 = vec![0u8; job.en2_size];
    en2[..n].copy_from_slice(&sol.extranonce2.to_le_bytes()[..n]);
    let extranonce = Extranonce::from_bytes(&en2)?;
    let merkle = template.compute_merkle_root(&extranonce)?;

    let version = template.version.base().to_consensus() as u32;
    let mut header = [0u8; 80];
    header[0..4].copy_from_slice(&version.to_le_bytes());
    header[4..36].copy_from_slice(template.prev_blockhash.as_byte_array());
    header[36..68].copy_from_slice(merkle.as_byte_array());
    header[68..72].copy_from_slice(&sol.ntime.to_le_bytes());
    header[72..76].copy_from_slice(&template.bits.to_consensus().to_le_bytes());
    header[76..80].copy_from_slice(&sol.nonce.to_be_bytes());

    let hash = BlockHash::from_byte_array(sha256d::Hash::hash(&header).to_byte_array());
    if !task.share_target.is_met_by(hash) {
        return Ok(None);
    }
    Ok(Some(Share {
        nonce: sol.nonce.swap_bytes(),
        hash,
        version: Version::from_consensus(version as i32),
        ntime: sol.ntime,
        extranonce: Some(extranonce),
        expected_work: task.share_target.to_work(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backplane::BoardRegistry;
    use crate::job_source::test_blocks::block_881423;
    use crate::job_source::{
        ExtranonceRange, GeneralPurposeBits, JobTemplate, MerkleRootKind, VersionTemplate,
    };
    use crate::types::Difficulty;

    fn apollo_device() -> UsbDeviceInfo {
        UsbDeviceInfo {
            vid: msp::USB_VID,
            pid: msp::USB_PID,
            manufacturer: Some("BCO".into()),
            product: Some("BCO SLV #620033001950324E31323320".into()),
            serial_number: Some("620033001950324E31323320".into()),
            ..Default::default()
        }
    }

    fn test_task() -> HashTask {
        let en = block_881423::EXTRANONCE;
        let template = Arc::new(JobTemplate {
            id: "test".into(),
            prev_blockhash: BlockHash::from_byte_array([0x11; 32]),
            version: VersionTemplate::new(
                Version::from_consensus(0x2000_0000),
                GeneralPurposeBits::none(),
            )
            .unwrap(),
            bits: bitcoin::pow::CompactTarget::from_consensus(0x1703_4219),
            share_target: Difficulty::from(100_u64).to_target(),
            time: block_881423::TIME,
            merkle_root: MerkleRootKind::Computed(crate::job_source::MerkleRootTemplate {
                coinbase_prefix: block_881423::coinbase_prefix_bytes().to_vec(),
                extranonce_prefix: block_881423::extranonce_prefix_bytes().to_vec(),
                extranonce_range: ExtranonceRange::full(en.width()).unwrap(),
                coinbase_suffix: block_881423::coinbase_suffix_bytes().to_vec(),
                merkle_branches: block_881423::MERKLE_BRANCHES.clone(),
            }),
        });
        let (share_tx, _share_rx) = mpsc::channel(4);
        HashTask {
            template,
            extranonce_range: Some(ExtranonceRange::full(en.width()).unwrap()),
            extranonce: Some(en),
            share_target: Difficulty::from(100_u64).to_target(),
            ntime: block_881423::TIME,
            share_tx,
        }
    }

    #[test]
    fn registry_finds_apollo_gen1() {
        let desc = BoardRegistry
            .find_descriptor(&apollo_device())
            .expect("Apollo Gen 1 descriptor");
        assert_eq!(desc.name, "Apollo BTC Gen 1");
    }

    #[test]
    fn apollo_settings_apply_to_board_config() {
        let mut cfg = msp::Config::default();
        let s = crate::settings::ApolloSettings {
            osc: 40,
            ocp: 60,
            ao_mode: true,
            fan_pwm: 80,
        };
        apply_apollo_settings(&mut cfg, &s);
        let p = cfg.encode();
        assert_eq!(p[0x52], 40);
        assert_eq!(p[0x26], 60);
        assert_eq!(p[0x5a], 1);
        assert_eq!(&p[0x46..0x4a], &80u32.to_le_bytes());
        assert_eq!(&p[0x4a..0x4e], &80u32.to_le_bytes());
    }

    #[test]
    fn registry_ignores_other_stm32_devices() {
        let mut device = apollo_device();
        device.product = Some("STM32 Virtual ComPort".into());
        assert!(BoardRegistry.find_descriptor(&device).is_none());
    }

    #[test]
    fn job_layout_rebuilds_block_881423_coinbase() {
        let task = test_task();
        let en = task.extranonce.expect("extranonce");
        let job = build_job(&task, &en, 100).unwrap();
        assert_eq!(job.job_id, 100);
        let payload = job.encode().unwrap();
        assert_eq!(payload.len(), msp::JOB_LEN);

        let prefix_len = block_881423::coinbase_prefix_bytes().len();
        let en_prefix_len = block_881423::extranonce_prefix_bytes().len();
        let head_len = prefix_len + en_prefix_len;
        let blocks = job.cb_midstate_blocks as usize;
        assert_eq!(blocks, head_len / 64);
        assert_eq!(job.en2_offset as usize, head_len % 64);
        assert_eq!(job.en2_size as usize, en.width());

        // The slave inserts en2 at en2_offset in cb_tail. Doing the same here
        // must rebuild the golden coinbase bytes.
        let en_bytes: Vec<u8> = en.into();
        let mut coinbase = Vec::new();
        coinbase.extend_from_slice(&block_881423::coinbase_prefix_bytes()[..prefix_len]);
        coinbase.extend_from_slice(block_881423::extranonce_prefix_bytes());
        coinbase.extend_from_slice(&en_bytes);
        coinbase.extend_from_slice(block_881423::coinbase_suffix_bytes());
        assert_eq!(coinbase.as_slice(), block_881423::COINBASE_TX);

        // The slave overwrites extranonce2 at en2_offset inside the tail.
        let mut rebuilt_tail = job.cb_tail.clone();
        let off = job.en2_offset as usize;
        rebuilt_tail[off..off + en_bytes.len()].copy_from_slice(&en_bytes);
        assert_eq!(rebuilt_tail.as_slice(), &coinbase[blocks * 64..]);
    }

    #[test]
    fn job_payload_prev_hash_is_in_notify_order() {
        let task = test_task();
        let en = task.extranonce.unwrap();
        let job = build_job(&task, &en, 100).unwrap();
        let mut expected = *task.template.prev_blockhash.as_byte_array();
        for word in expected.chunks_exact_mut(4) {
            word.reverse();
        }
        assert_eq!(job.prev_hash, expected);
    }

    #[test]
    fn verify_share_rejects_missed_target() {
        let task = test_task();
        let en = task.extranonce.unwrap();
        let job = build_job(&task, &en, 100).unwrap();
        let active = ActiveJob {
            job_id: 100,
            template: task.template.clone(),
            en2_size: job.en2_size as usize,
        };
        let sol = msp::Solution {
            job_id: 100,
            extranonce2: 0,
            ntime: block_881423::TIME,
            nonce: 0,
            share_difficulty: 0,
        };
        // Difficulty 100 target is not met by an arbitrary nonce.
        let base_v = task.template.version.base().to_consensus() as u32;
        let mut header = [0u8; 80];
        header[0..4].copy_from_slice(&base_v.to_le_bytes());
        header[4..36].copy_from_slice(task.template.prev_blockhash.as_byte_array());
        let merkle = task.template.compute_merkle_root(&en).unwrap();
        header[36..68].copy_from_slice(merkle.as_byte_array());
        header[68..72].copy_from_slice(&sol.ntime.to_le_bytes());
        header[72..76].copy_from_slice(&task.template.bits.to_consensus().to_le_bytes());
        header[76..80].copy_from_slice(&sol.nonce.to_be_bytes());
        let hash = BlockHash::from_byte_array(sha256d::Hash::hash(&header).to_byte_array());
        assert!(!task.share_target.is_met_by(hash));
        assert!(verify_share(&sol, &active, &task).unwrap().is_none());
    }

    #[test]
    fn verify_share_matches_captured_board_solution() {
        use crate::job_source::MerkleRootTemplate;

        // Job b2 sent to the board, and one solution the board reported for it
        // (the board measured share difficulty 15). The expected header and
        // hash were computed independently from the pool's validation rules.
        let expected_hash = hex::decode(
            "21b4d3747a940311fa56c62a90e4aa818d4de87c5edc512acf24a42688c39e84",
        )
        .unwrap();
        let share_target =
            Difficulty::from_hash(&BlockHash::from_byte_array(expected_hash.clone().try_into().unwrap()))
                .to_target();
        let template = Arc::new(JobTemplate {
            id: "b2".into(),
            prev_blockhash: BlockHash::from_byte_array(
                hex::decode("1bf23a9a1047b4a9bf9800ca8a0a3634267e7af576ae01000000000000000000")
                    .unwrap()
                    .try_into()
                    .unwrap(),
            ),
            version: VersionTemplate::new(
                Version::from_consensus(0x2000_0000),
                GeneralPurposeBits::none(),
            )
            .unwrap(),
            bits: bitcoin::pow::CompactTarget::from_consensus(0x1702_1709),
            share_target,
            time: 0x6b2e_e4fe,
            merkle_root: MerkleRootKind::Computed(MerkleRootTemplate {
                coinbase_prefix: hex::decode("02000000010000000000000000000000000000000000000000000000000000000000000000ffffffff1eabababababababababababababababababab").unwrap(),
                extranonce_prefix: hex::decode("11223344").unwrap(),
                extranonce_range: ExtranonceRange::full(4).unwrap(),
                coinbase_suffix: hex::decode("00000000ffffffff010000000000000000015100000000").unwrap(),
                merkle_branches: vec![],
            }),
        });
        let (share_tx, _share_rx) = mpsc::channel(4);
        let task = HashTask {
            template: template.clone(),
            extranonce_range: Some(ExtranonceRange::full(4).unwrap()),
            extranonce: None,
            share_target: template.share_target,
            ntime: template.time,
            share_tx,
        };
        let active = ActiveJob {
            job_id: 101,
            template: template.clone(),
            en2_size: 4,
        };
        let sol = msp::Solution {
            job_id: 101,
            extranonce2: 0x3fa,
            ntime: 0x6b2e_e4ff,
            nonce: 0xa48f_50e3,
            share_difficulty: 15,
        };
        let share = verify_share(&sol, &active, &task)
            .unwrap()
            .expect("captured solution hash matches");
        assert_eq!(
            hex::encode(share.hash.as_byte_array()),
            "21b4d3747a940311fa56c62a90e4aa818d4de87c5edc512acf24a42688c39e84"
        );
        // Submitted nonce is the big-endian hex the pool lays down little-endian;
        // it equals the raw slot bytes the board reports for the nonce.
        assert_eq!(format!("{:08x}", share.nonce), "e3508fa4");
        assert_eq!(share.ntime, 0x6b2e_e4ff);
        assert_eq!(
            share.extranonce,
            Some(Extranonce::from_bytes(&[0xfa, 0x03, 0x00, 0x00]).unwrap())
        );
    }
}
