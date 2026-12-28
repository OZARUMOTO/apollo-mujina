//! Daemon lifecycle management for mujina-miner.
//!
//! This module handles the core daemon functionality including initialization,
//! task management, signal handling, and graceful shutdown.

use std::sync::Arc;

use tokio::signal::unix::{self, SignalKind};
use tokio::sync::{mpsc, watch};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::api_client::types::MinerTelemetry;
use crate::tracing::prelude::*;
use crate::{
    api::{self, ApiConfig, commands::SchedulerCommand},
    backplane::Backplane,
    cpu_miner::CpuMinerConfig,
    job_source::{
        SourceCommand, SourceEvent,
        dummy::DummySource,
        forced_rate::{ForcedRateConfig, ForcedRateSource},
        stratum_v1::StratumV1Source,
    },
    scheduler::{self, SourceRegistration, ThreadRegistration},
    settings::{PoolSettings, Settings, SettingsStore},
    types::HashRate,
    stratum_v1::{PoolConfig as StratumPoolConfig, TcpConnector},
    transport::{CpuDeviceInfo, Device, TransportEvent, UsbTransport, cpu as cpu_transport},
};

/// The main daemon.
pub struct Daemon {
    shutdown: CancellationToken,
    tracker: TaskTracker,
}

impl Daemon {
    /// Create a new daemon instance.
    pub fn new() -> Self {
        Self {
            shutdown: CancellationToken::new(),
            tracker: TaskTracker::new(),
        }
    }

    /// Run the daemon until shutdown is requested.
    pub async fn run(self) -> anyhow::Result<()> {
        // Create channels for component communication. Each transport gets its
        // own event channel; the backplane waits for one enumeration completion
        // per channel.
        let (thread_tx, thread_rx) = mpsc::channel::<ThreadRegistration>(10);
        let (source_reg_tx, source_reg_rx) = mpsc::channel::<SourceRegistration>(10);
        let mut transport_rxs: Vec<mpsc::Receiver<TransportEvent>> = Vec::new();

        // Create and start USB transport discovery
        if std::env::var("MUJINA_USB_DISABLE").is_err() {
            let (usb_tx, usb_rx) = mpsc::channel::<TransportEvent>(100);
            let usb_transport = UsbTransport::new(usb_tx);
            if let Err(e) = usb_transport.start_discovery(self.shutdown.clone()).await {
                error!("Failed to start USB discovery: {}", e);
            }
            transport_rxs.push(usb_rx);
        } else {
            info!("USB discovery disabled (MUJINA_USB_DISABLE set)");
        }

        // Inject CPU miner virtual device if configured
        if let Some(config) = CpuMinerConfig::from_env() {
            info!(
                threads = config.thread_count,
                duty = config.duty_percent,
                "CPU miner enabled"
            );
            let (cpu_tx, cpu_rx) = mpsc::channel::<TransportEvent>(100);
            let device = TransportEvent::Connected(Device::Cpu(CpuDeviceInfo {
                device_id: cpu_transport::DeviceId::new(format!(
                    "cpu-{}x{}%",
                    config.thread_count, config.duty_percent
                )),
                thread_count: config.thread_count,
                duty_percent: config.duty_percent,
            }));
            // Send the device and its enumeration completion, then drop the
            // sender; the CPU transport has no further events.
            if let Err(e) = cpu_tx.send(device).await {
                error!("Failed to send CPU miner event: {}", e);
            }
            let _ = cpu_tx
                .send(TransportEvent::InitialEnumerationComplete)
                .await;
            transport_rxs.push(cpu_rx);
        }

        // Board registration channel: backplane forwards board
        // registrations here, the API server collects and serves them.
        let (board_reg_tx, board_reg_rx) = mpsc::channel(10);

        // Create and start backplane
        let backplane = Backplane::new(transport_rxs, thread_tx, board_reg_tx);
        self.tracker.spawn(backplane.run(self.shutdown.clone()));

        // Runtime settings: loaded from the settings file, or from the
        // environment on first start. The API can change them at runtime.
        let (settings_store, settings_warning) =
            SettingsStore::load(crate::settings::default_path());
        if let Some(warning) = settings_warning {
            warn!("{warning}");
        }
        let settings_store = Arc::new(settings_store);
        crate::settings::install(settings_store.clone());
        let pool_settings = settings_store.get().pool;
        info!(
            pool = %pool_settings.url,
            user = %pool_settings.user,
            osc = settings_store.get().apollo.osc,
            ocp = settings_store.get().apollo.ocp,
            "Loaded settings"
        );

        // Miner state channel: scheduler publishes snapshots, API serves them.
        let (miner_telemetry_tx, miner_telemetry_rx) = watch::channel(MinerTelemetry::default());

        // Command channel: API sends commands, scheduler processes them.
        let (scheduler_cmd_tx, scheduler_cmd_rx) = mpsc::channel::<SchedulerCommand>(16);

        // Create job source (Stratum v1 or Dummy).
        let (source_event_tx, source_event_rx) = mpsc::channel::<SourceEvent>(100);
        let (source_cmd_tx, source_cmd_rx) = mpsc::channel::<SourceCommand>(10);

        if !pool_settings.url.is_empty() {
            let name = PoolSettings::source_name(&pool_settings.url);
            source_reg_tx
                .send(SourceRegistration {
                    name,
                    url: Some(pool_settings.url.clone()),
                    event_rx: source_event_rx,
                    command_tx: source_cmd_tx.clone(),
                })
                .await?;

            self.tracker.spawn(run_pool_supervisor(
                settings_store.subscribe(),
                source_event_tx,
                source_cmd_rx,
                scheduler_cmd_tx.clone(),
                self.shutdown.clone(),
                pool_settings,
            ));
        } else {
            // Use DummySource
            info!("Using dummy job source (set the pool URL in OZ-OS settings to use Stratum v1)");

            let dummy_source = DummySource::new(
                source_cmd_rx,
                source_event_tx,
                self.shutdown.clone(),
                tokio::time::Duration::from_secs(30),
            )?;

            source_reg_tx
                .send(SourceRegistration {
                    name: "dummy".into(),
                    url: None,
                    event_rx: source_event_rx,
                    command_tx: source_cmd_tx,
                })
                .await?;

            self.tracker.spawn(async move {
                if let Err(e) = dummy_source.run().await {
                    error!("DummySource error: {}", e);
                }
            });
        }

        // Start the scheduler
        self.tracker.spawn(scheduler::task(
            self.shutdown.clone(),
            thread_rx,
            source_reg_rx,
            miner_telemetry_tx,
            scheduler_cmd_rx,
        ));

        // Start the API server
        self.tracker.spawn({
            let shutdown = self.shutdown.clone();
            async move {
                // ASCII 'M' (77) + 'U' (85) = 7785
                const API_PORT: u16 = 7785;

                let bind_addr = match std::env::var("MUJINA_API_LISTEN") {
                    Ok(addr) if addr.contains(':') => addr,
                    Ok(addr) => format!("{addr}:{API_PORT}"),
                    Err(_) => format!("127.0.0.1:{API_PORT}"),
                };
                let config = ApiConfig { bind_addr };
                if let Err(e) = api::serve(
                    config,
                    shutdown,
                    miner_telemetry_rx,
                    board_reg_rx,
                    scheduler_cmd_tx,
                    settings_store,
                )
                .await
                {
                    error!("API server error: {}", e);
                }
            }
        });

        self.tracker.close();

        info!("Started.");
        info!("For debugging, set MUJINA_LOG=debug or trace.");

        // Install signal handlers
        let mut sigint = unix::signal(SignalKind::interrupt())?;
        let mut sigterm = unix::signal(SignalKind::terminate())?;

        // Wait for shutdown signal
        tokio::select! {
            _ = sigint.recv() => {
                info!("Received SIGINT.");
            },
            _ = sigterm.recv() => {
                info!("Received SIGTERM.");
            },
        }

        // Initiate shutdown
        self.shutdown.cancel();

        // Wait for all tasks to complete
        self.tracker.wait().await;
        info!("Exiting.");

        Ok(())
    }
}

/// Builds the Stratum pool config from the saved pool settings.
fn stratum_config(pool: &PoolSettings) -> StratumPoolConfig {
    StratumPoolConfig {
        url: pool.url.clone(),
        username: pool.user.clone(),
        password: pool.pass.clone(),
        user_agent: "mujina-miner/0.1.0-alpha".to_string(),
    }
}

/// Keeps the pool source alive and swaps it when the pool settings change.
///
/// The scheduler keeps one source registration with fixed channels. This task
/// owns the source side of those channels and starts a fresh Stratum source
/// for each pool configuration. A pool change cancels the old connection,
/// clears old jobs, updates the source name shown by the API, and connects
/// to the new pool.
async fn run_pool_supervisor(
    mut settings_rx: watch::Receiver<Settings>,
    outer_event_tx: mpsc::Sender<SourceEvent>,
    mut outer_cmd_rx: mpsc::Receiver<SourceCommand>,
    scheduler_cmd_tx: mpsc::Sender<SchedulerCommand>,
    shutdown: CancellationToken,
    mut pool: PoolSettings,
) {
    // The scheduler sends its hashrate once and then only on changes. The
    // last value is replayed to every new source so it connects right away
    // instead of waiting for a hashrate update that may never come.
    let mut last_hashrate: Option<HashRate> = None;

    loop {
        let (gen_event_tx, mut gen_event_rx) = mpsc::channel::<SourceEvent>(100);
        let (gen_cmd_tx, gen_cmd_rx) = mpsc::channel::<SourceCommand>(10);
        let cancel = CancellationToken::new();
        let mut tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
        let config = stratum_config(&pool);
        let url = pool.url.clone();

        // Optionally wrap with ForcedRateSource for testing.
        if let Some(forced_rate_config) = ForcedRateConfig::from_env() {
            info!(
                rate = %forced_rate_config.target_rate,
                "Forced share rate wrapper enabled"
            );
            let (inner_event_tx, inner_event_rx) = mpsc::channel::<SourceEvent>(100);
            let (inner_cmd_tx, inner_cmd_rx) = mpsc::channel::<SourceCommand>(10);
            let stratum_source = StratumV1Source::new(
                config,
                inner_cmd_rx,
                inner_event_tx,
                cancel.clone(),
                Box::new(TcpConnector::new(url)),
            );
            tasks.push(tokio::spawn(async move {
                if let Err(e) = stratum_source.run().await {
                    error!("Stratum v1 source error: {}", e);
                }
            }));
            let wrapper = ForcedRateSource::new(
                forced_rate_config,
                inner_event_rx,
                gen_event_tx,
                inner_cmd_tx,
                gen_cmd_rx,
                cancel.clone(),
            );
            tasks.push(tokio::spawn(async move {
                if let Err(e) = wrapper.run().await {
                    error!("Forced rate wrapper error: {}", e);
                }
            }));
        } else {
            let stratum_source = StratumV1Source::new(
                config,
                gen_cmd_rx,
                gen_event_tx,
                cancel.clone(),
                Box::new(TcpConnector::new(url)),
            );
            tasks.push(tokio::spawn(async move {
                if let Err(e) = stratum_source.run().await {
                    error!("Stratum v1 source error: {}", e);
                }
            }));
        }

        if let Some(rate) = last_hashrate {
            let _ = gen_cmd_tx.send(SourceCommand::UpdateHashRate(rate)).await;
        }

        let mut next_pool: Option<PoolSettings> = None;
        let mut source_stopped = false;
        let mut scheduler_gone = false;

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    cancel.cancel();
                    for task in &tasks {
                        task.abort();
                    }
                    return;
                }
                changed = settings_rx.changed() => {
                    if changed.is_err() {
                        continue;
                    }
                    let new_pool = settings_rx.borrow_and_update().pool.clone();
                    if new_pool != pool && !new_pool.url.is_empty() {
                        next_pool = Some(new_pool);
                        break;
                    }
                }
                event = gen_event_rx.recv() => match event {
                    Some(event) => {
                        if outer_event_tx.send(event).await.is_err() {
                            scheduler_gone = true;
                            break;
                        }
                    }
                    None => {
                        source_stopped = true;
                        break;
                    }
                },
                command = outer_cmd_rx.recv() => match command {
                    Some(command) => {
                        if let SourceCommand::UpdateHashRate(rate) = &command {
                            last_hashrate = Some(*rate);
                        }
                        let _ = gen_cmd_tx.send(command).await;
                    }
                    None => {
                        scheduler_gone = true;
                        break;
                    }
                },
            }
        }

        cancel.cancel();
        for task in &tasks {
            task.abort();
        }
        let _ = outer_event_tx.send(SourceEvent::ClearJobs).await;
        if scheduler_gone {
            return;
        }

        if let Some(new_pool) = next_pool {
            info!(
                pool = %new_pool.url,
                user = %new_pool.user,
                "Pool settings changed; connecting to new pool"
            );
            pool = new_pool;
            let _ = scheduler_cmd_tx
                .send(SchedulerCommand::SetSourceInfo {
                    name: PoolSettings::source_name(&pool.url),
                    url: Some(pool.url.clone()),
                })
                .await;
            continue;
        }

        if source_stopped {
            // A fatal pool error (for example bad login) stops the source.
            // Wait a little, still listen for settings or shutdown, then retry.
            warn!("Pool source stopped; retrying in 5 seconds");
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
                _ = shutdown.cancelled() => return,
                changed = settings_rx.changed() => {
                    if changed.is_ok() {
                        let new_pool = settings_rx.borrow_and_update().pool.clone();
                        if new_pool != pool && !new_pool.url.is_empty() {
                            pool = new_pool;
                            let _ = scheduler_cmd_tx
                                .send(SchedulerCommand::SetSourceInfo {
                                    name: PoolSettings::source_name(&pool.url),
                                    url: Some(pool.url.clone()),
                                })
                                .await;
                        }
                    }
                }
            }
        }
    }
}

impl Default for Daemon {
    fn default() -> Self {
        Self::new()
    }
}
