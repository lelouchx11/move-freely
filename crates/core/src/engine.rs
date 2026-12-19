//! Unified peer-to-peer multi-device KVM engine coordinating transport,
//! discovery, topology, input capture/injection, clipboard sync, and state events.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use mf_protocol::{
    BinaryChunk, BoundaryMode, ClusterTopology, DeviceId, DevicePlacement,
    DeviceTopology, EdgeMask, EdgeResistanceTracker, Message,
    ModifierFlags, Monitor, OsKind, PeerCapabilities, PointerRoutingState, RoutingTopology,
    StepOutcome,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::autostart;
use crate::clipboard::platform::{new_platform_clipboard, ClipboardBackend, MemoryClipboard};
use crate::clipboard::{build_chunks_for_bytes, ClipboardPayload, ClipboardSyncCoordinator, FileOffer, CHUNK_SIZE};
use crate::config::{default_data_dir, AppConfig};
use crate::discovery::{local_ip_addresses, DiscoveredPeer, DiscoveryService};
use crate::input::headless::{new_headless_capture, HeadlessCaptureController, HeadlessInjector};
use crate::input::{
    check_permissions, enumerate_monitors, new_native_injector, open_permission_settings,
    remap_key_for_target, start_native_capture, CaptureController, HeldInputTracker, InputEvent,
    PermissionStatus, PlatformInjector,
};
use crate::network::{IncomingEvents, LocalAdvertiseState, NetworkEvent, NetworkManager, PeerInfo};
use crate::security::{DeviceIdentity, PairingManager, PairingStatus, TrustedPeerStore};

/// Selects real OS hardware backends vs virtual/headless backends for testing and `--echo` mode.
#[derive(Clone)]
pub enum EngineMode {
    Native,
    Headless {
        echo: bool,
        monitors: Vec<Monitor>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerView {
    pub device_id: DeviceId,
    pub name: String,
    pub display_name: String,
    pub os: OsKind,
    pub arch: mf_protocol::ArchKind,
    pub enabled: bool,
    pub connected: bool,
    pub latency_ms: u64,
    pub addr: Option<String>,
    pub monitors: Vec<Monitor>,
    pub capabilities: PeerCapabilities,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalDeviceView {
    pub device_id: DeviceId,
    pub name: String,
    pub os: OsKind,
    pub arch: mf_protocol::ArchKind,
    pub listen_port: u16,
    pub local_ips: Vec<String>,
    pub monitors: Vec<Monitor>,
    pub permissions: PermissionStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingPairView {
    pub request_id: u64,
    pub device_id: DeviceId,
    pub name: String,
    pub os: OsKind,
    pub addr: String,
    pub pin: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterSnapshot {
    pub local: LocalDeviceView,
    pub sharing_enabled: bool,
    pub active_controller_epoch: u64,
    pub active_controller: DeviceId,
    pub focused_device: DeviceId,
    pub is_grabbing: bool,
    pub peers: Vec<PeerView>,
    pub discovered: Vec<DiscoveredPeer>,
    pub pairing: PairingStatus,
    pub pending_pair_requests: Vec<PendingPairView>,
    pub topology: ClusterTopology,
    pub config: AppConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data")]
pub enum EngineEvent {
    Snapshot(ClusterSnapshot),
    IncomingPair(PendingPairView),
    Notification { level: String, message: String },
}

pub enum EngineCommand {
    GetSnapshot(oneshot::Sender<ClusterSnapshot>),
    OpenPairingWindow {
        custom_pin: Option<String>,
        reply: oneshot::Sender<Result<PairingStatus>>,
    },
    ClosePairingWindow,
    RespondPairRequest {
        request_id: u64,
        accept: bool,
    },
    PairWithAddress {
        addr: SocketAddr,
        expected_id: Option<DeviceId>,
        pin: String,
        reply: oneshot::Sender<Result<()>>,
    },
    ConnectAddress {
        peer_id: DeviceId,
        addr: SocketAddr,
        reply: oneshot::Sender<Result<()>>,
    },
    DisconnectPeer(DeviceId),
    RenamePeer {
        device_id: DeviceId,
        alias: Option<String>,
    },
    SetPeerEnabled {
        device_id: DeviceId,
        enabled: bool,
    },
    RevokePeer(DeviceId),
    SetController(DeviceId),
    FocusDevice(DeviceId),
    EmergencyRelease,
    SetSharingEnabled(bool),
    UpdatePlacements {
        placements: Vec<DevicePlacement>,
        boundary_mode: BoundaryMode,
    },
    UpdateConfig(AppConfig),
    ClearClipboardCache,
    RefreshMonitors,
    OpenPermissionSettings(String),
    Shutdown,
}

/// Cloneable async handle to control the running [`MoveFreelyEngine`].
#[derive(Clone)]
pub struct EngineHandle {
    pub local_id: DeviceId,
    cmd_tx: mpsc::UnboundedSender<EngineCommand>,
    events_tx: broadcast::Sender<EngineEvent>,
}

impl EngineHandle {
    pub fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.events_tx.subscribe()
    }

    pub async fn snapshot(&self) -> Result<ClusterSnapshot> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx.send(EngineCommand::GetSnapshot(tx))?;
        Ok(rx.await?)
    }

    pub async fn open_pairing_window(&self, custom_pin: Option<String>) -> Result<PairingStatus> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx.send(EngineCommand::OpenPairingWindow {
            custom_pin,
            reply: tx,
        })?;
        rx.await?
    }

    pub fn close_pairing_window(&self) {
        let _ = self.cmd_tx.send(EngineCommand::ClosePairingWindow);
    }

    pub fn respond_pair_request(&self, request_id: u64, accept: bool) {
        let _ = self
            .cmd_tx
            .send(EngineCommand::RespondPairRequest { request_id, accept });
    }

    pub async fn pair_with_addr(
        &self,
        addr: SocketAddr,
        expected_id: Option<DeviceId>,
        pin: String,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx.send(EngineCommand::PairWithAddress {
            addr,
            expected_id,
            pin,
            reply: tx,
        })?;
        rx.await?
    }

    pub async fn connect_addr(&self, peer_id: DeviceId, addr: SocketAddr) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx.send(EngineCommand::ConnectAddress {
            peer_id,
            addr,
            reply: tx,
        })?;
        rx.await?
    }

    pub fn disconnect_peer(&self, id: DeviceId) {
        let _ = self.cmd_tx.send(EngineCommand::DisconnectPeer(id));
    }

    pub fn rename_peer(&self, device_id: DeviceId, alias: Option<String>) {
        let _ = self
            .cmd_tx
            .send(EngineCommand::RenamePeer { device_id, alias });
    }

    pub fn set_peer_enabled(&self, device_id: DeviceId, enabled: bool) {
        let _ = self
            .cmd_tx
            .send(EngineCommand::SetPeerEnabled { device_id, enabled });
    }

    pub fn revoke_peer(&self, device_id: DeviceId) {
        let _ = self.cmd_tx.send(EngineCommand::RevokePeer(device_id));
    }

    pub fn set_controller(&self, device_id: DeviceId) {
        let _ = self.cmd_tx.send(EngineCommand::SetController(device_id));
    }

    pub fn focus_device(&self, device_id: DeviceId) {
        let _ = self.cmd_tx.send(EngineCommand::FocusDevice(device_id));
    }

    pub fn emergency_release(&self) {
        let _ = self.cmd_tx.send(EngineCommand::EmergencyRelease);
    }

    pub fn set_sharing_enabled(&self, enabled: bool) {
        let _ = self.cmd_tx.send(EngineCommand::SetSharingEnabled(enabled));
    }

    pub fn update_placements(&self, placements: Vec<DevicePlacement>, boundary_mode: BoundaryMode) {
        let _ = self.cmd_tx.send(EngineCommand::UpdatePlacements {
            placements,
            boundary_mode,
        });
    }

    pub fn update_config(&self, config: AppConfig) {
        let _ = self.cmd_tx.send(EngineCommand::UpdateConfig(config));
    }

    pub fn clear_clipboard_cache(&self) {
        let _ = self.cmd_tx.send(EngineCommand::ClearClipboardCache);
    }

    pub fn refresh_monitors(&self) {
        let _ = self.cmd_tx.send(EngineCommand::RefreshMonitors);
    }

    pub fn open_permission_settings(&self, kind: String) {
        let _ = self
            .cmd_tx
            .send(EngineCommand::OpenPermissionSettings(kind));
    }

    pub fn shutdown(&self) {
        let _ = self.cmd_tx.send(EngineCommand::Shutdown);
    }
}

/// Optional direct access to headless test instrumentation when started in `EngineMode::Headless`.
pub struct HeadlessTestHandles {
    pub capture_tx: mpsc::UnboundedSender<InputEvent>,
    pub capture_ctrl: Arc<HeadlessCaptureController>,
    pub injector: HeadlessInjector,
    pub clipboard: Arc<Mutex<MemoryClipboard>>,
}

pub struct MoveFreelyEngine;

struct PendingPromptEntry {
    view: PendingPairView,
    responder: oneshot::Sender<bool>,
}

enum OutboundClipboard {
    Image(Vec<BinaryChunk>),
    Files(Vec<(u32, PathBuf)>),
}

struct PendingClipboardOffer {
    payload: Arc<OutboundClipboard>,
    sent_at: Instant,
}

struct EngineState {
    config_path: PathBuf,
    config: Arc<Mutex<AppConfig>>,
    local_id: DeviceId,
    local_monitors: Vec<Monitor>,
    permissions: PermissionStatus,
    actual_listen_port: u16,

    // Ownership & routing state
    controller_epoch: u64,
    active_controller: DeviceId,
    focused_device: DeviceId,
    remote_routing: Option<PointerRoutingState>,
    receiving_input: bool,
    routing_topology: Option<RoutingTopology>,
    local_resistance: EdgeResistanceTracker,
    emergency_cooldown_until: Option<Instant>,
    remote_held: HeldInputTracker,
    last_local_sync_sent: Instant,

    // Connected & discovered peer metadata
    connected_peers: HashMap<DeviceId, PeerInfo>,
    discovered_peers: Vec<DiscoveredPeer>,
    reconnect_backoff: HashMap<DeviceId, (Instant, u32)>,

    // Pending pair prompts
    next_prompt_id: u64,
    pending_prompts: HashMap<u64, PendingPromptEntry>,

    // Subsystems
    net: NetworkManager,
    discovery: DiscoveryService,
    capture_ctrl: Option<Arc<dyn CaptureController>>,
    injector: Option<Box<dyn PlatformInjector>>,
    clipboard_coord: Arc<Mutex<ClipboardSyncCoordinator>>,
    clipboard_offers: HashMap<(DeviceId, u64), PendingClipboardOffer>,
    clipboard_backend: Arc<Mutex<Box<dyn ClipboardBackend>>>,
    events_tx: broadcast::Sender<EngineEvent>,
    started_at: Instant,
}

impl MoveFreelyEngine {
    pub async fn start(
        data_dir: Option<PathBuf>,
        override_config: Option<AppConfig>,
        mode: EngineMode,
    ) -> Result<(EngineHandle, Option<HeadlessTestHandles>)> {
        let data_dir = data_dir.unwrap_or_else(default_data_dir);
        std::fs::create_dir_all(&data_dir)?;
        let config_path = data_dir.join("config.toml");

        let override_was_set = override_config.is_some();
        let mut cfg = match override_config {
            Some(mut c) => {
                c.normalize_input_settings();
                c.save(&config_path)?;
                c
            }
            None => AppConfig::load_or_create(&config_path)?,
        };
        if matches!(mode, EngineMode::Native) && !override_was_set {
            let os_autostart = autostart::is_launch_on_startup_enabled();
            if cfg.launch_on_startup != os_autostart {
                cfg.launch_on_startup = os_autostart;
                let _ = cfg.save(&config_path);
            }
        }

        let identity = DeviceIdentity::load_or_generate(&data_dir)?;
        let trust_store = TrustedPeerStore::load_or_create(&data_dir)?;
        let pairing = Arc::new(PairingManager::new());

        let (local_monitors, permissions, mut capture_rx_opt, capture_ctrl, injector, headless_handles) =
            match mode {
                EngineMode::Native => {
                    let mons = enumerate_monitors();
                    let mut perms = check_permissions(false);
                    let (cap_rx, cap_ctrl) = match start_native_capture() {
                        Ok(s) => (Some(s.events), Some(s.controller)),
                        Err(e) => {
                            tracing::warn!(error = %e, "native input capture unavailable");
                            (None, None)
                        }
                    };
                    let inj = match new_native_injector() {
                        Ok(i) => Some(i),
                        Err(e) => {
                            tracing::warn!(error = %e, "native input injection unavailable");
                            None
                        }
                    };
                    perms.can_capture &= cap_ctrl.is_some();
                    perms.can_inject &= inj.is_some();
                    (mons, perms, cap_rx, cap_ctrl, inj, None)
                }
                EngineMode::Headless { echo, monitors } => {
                    let mons = if monitors.is_empty() {
                        vec![crate::input::default_fallback_monitor()]
                    } else {
                        monitors
                    };
                    let perms = PermissionStatus {
                        accessibility_granted: true,
                        input_monitoring_granted: true,
                        can_capture: true,
                        can_inject: true,
                        session_type: "headless".into(),
                        summary: "Headless virtual backend active".into(),
                        action_hint: None,
                    };
                    let (cap_sess, cap_tx, cap_ctrl) = new_headless_capture();
                    let inj = HeadlessInjector::new(echo);
                    let mem_clip = Arc::new(Mutex::new(MemoryClipboard::default()));
                    let handles = HeadlessTestHandles {
                        capture_tx: cap_tx,
                        capture_ctrl: cap_ctrl.clone(),
                        injector: inj.clone(),
                        clipboard: mem_clip,
                    };
                    (
                        mons,
                        perms,
                        Some(cap_sess.events),
                        Some(cap_ctrl as Arc<dyn CaptureController>),
                        Some(Box::new(inj) as Box<dyn PlatformInjector>),
                        Some(handles),
                    )
                }
            };

        let local_id = identity.device_id.clone();
        // Ensure local device has a placement entry
        if !cfg.placements.iter().any(|p| p.device_id == local_id) {
            cfg.placements.push(DevicePlacement {
                device_id: local_id.clone(),
                x: 0,
                y: 0,
                enabled_edges: EdgeMask::default(),
            });
            let _ = cfg.save(&config_path);
        }

        let shared_cfg = Arc::new(Mutex::new(cfg.clone()));
        let (net_tx, net_rx) = mpsc::unbounded_channel::<NetworkEvent>();
        let mut incoming_events = IncomingEvents::new(net_rx);
        let capabilities = PeerCapabilities {
            can_capture: permissions.can_capture,
            can_inject: permissions.can_inject && cfg.sharing_enabled,
            clipboard_text: cfg.clipboard.enabled && cfg.clipboard.sync_text,
            clipboard_image: cfg.clipboard.enabled && cfg.clipboard.sync_images,
            clipboard_files: cfg.clipboard.enabled && cfg.clipboard.sync_files,
            wayland_session: permissions.session_type == "wayland",
            status_note: permissions.action_hint.clone(),
        };

        let net = NetworkManager::new(
            identity.clone(),
            trust_store.clone(),
            pairing.clone(),
            shared_cfg.clone(),
            LocalAdvertiseState {
                name: cfg.device_name.clone(),
                monitors: local_monitors.clone(),
                capabilities,
                active_controller: Some((1, local_id.clone())),
            },
            net_tx,
        );

        let (mut shut_tx, shut_rx) = watch::channel(false);
        let (listen_addr, mut listener_task) = net
            .start_listener_on(&cfg.bind_ip, cfg.listen_port, shut_rx)
            .await?;
        let actual_port = listen_addr.port();

        let discovery = DiscoveryService::start(
            local_id.clone(),
            &cfg.device_name,
            actual_port,
            false,
        )?;
        let mut disc_rx = discovery.subscribe();

        let (events_tx, _) = broadcast::channel(64);
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<EngineCommand>();

        let staging_root = std::env::temp_dir().join(format!("move-freely-clip-{}", local_id.short()));
        let clipboard_coord = Arc::new(Mutex::new(ClipboardSyncCoordinator::new(
            local_id.clone(),
            staging_root,
        )));

        let clipboard_backend: Arc<Mutex<Box<dyn ClipboardBackend>>> = match &headless_handles {
            Some(h) => Arc::new(Mutex::new(Box::new(SharedMemoryClipboardAdapter(
                h.clipboard.clone(),
            )))),
            None => {
                let backend: Box<dyn ClipboardBackend> = new_platform_clipboard()
                    .unwrap_or_else(|_| Box::new(MemoryClipboard::default()));
                Arc::new(Mutex::new(backend))
            }
        };

        let mut state = EngineState {
            config_path,
            config: shared_cfg,
            local_id: local_id.clone(),
            local_monitors,
            permissions,
            actual_listen_port: actual_port,
            controller_epoch: 1,
            active_controller: local_id.clone(),
            focused_device: local_id.clone(),
            remote_routing: None,
            receiving_input: false,
            routing_topology: None,
            local_resistance: EdgeResistanceTracker::default(),
            emergency_cooldown_until: None,
            remote_held: HeldInputTracker::default(),
            last_local_sync_sent: Instant::now(),
            connected_peers: HashMap::new(),
            discovered_peers: Vec::new(),
            reconnect_backoff: HashMap::new(),
            next_prompt_id: 1,
            pending_prompts: HashMap::new(),
            net,
            discovery,
            capture_ctrl,
            injector,
            clipboard_coord,
            clipboard_offers: HashMap::new(),
            clipboard_backend,
            events_tx: events_tx.clone(),
            started_at: Instant::now(),
        };

        let handle = EngineHandle {
            local_id: local_id.clone(),
            cmd_tx: cmd_tx.clone(),
            events_tx: events_tx.clone(),
        };

        // Main event-loop task
        tokio::spawn(async move {
            let mut supervisor_tick = tokio::time::interval(Duration::from_secs(1));
            supervisor_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut clip_tick = tokio::time::interval(Duration::from_millis(250));
            clip_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut last_wall = SystemTime::now();
            let mut last_clip_token: Option<u64> = None;
            let mut clip_poll_counter: u32 = 0;

            loop {
                tokio::select! {
                    Some(cmd) = cmd_rx.recv() => {
                        if matches!(cmd, EngineCommand::Shutdown) {
                            state.shutdown();
                            let _ = shut_tx.send(true);
                            let _ = listener_task.await;
                            break;
                        }
                        if let EngineCommand::UpdateConfig(mut new_cfg) = cmd {
                            new_cfg.bind_ip = new_cfg.bind_ip.trim().to_string();
                            let (old_bind_ip, old_port) = {
                                let c = state.config.lock().unwrap();
                                (c.bind_ip.clone(), c.listen_port)
                            };
                            if new_cfg.bind_ip != old_bind_ip || new_cfg.listen_port != old_port {
                                if new_cfg.bind_ip.parse::<std::net::IpAddr>().is_err() {
                                    state.notify(
                                        "error",
                                        format!("Invalid bind IP '{}'; keeping {old_bind_ip}:{old_port}", new_cfg.bind_ip),
                                    );
                                    new_cfg.bind_ip = old_bind_ip;
                                    new_cfg.listen_port = old_port;
                                } else {
                                    let _ = shut_tx.send(true);
                                    let _ = listener_task.await;
                                    let (new_shut_tx, new_shut_rx) = watch::channel(false);
                                    match state
                                        .net
                                        .start_listener_on(&new_cfg.bind_ip, new_cfg.listen_port, new_shut_rx)
                                        .await
                                    {
                                        Ok((addr, task)) => {
                                            shut_tx = new_shut_tx;
                                            listener_task = task;
                                            state.actual_listen_port = addr.port();
                                            let pairing_open = state.net.pairing.current_pin().is_some();
                                            let _ = state.discovery.advertise(
                                                &new_cfg.device_name,
                                                state.actual_listen_port,
                                                pairing_open,
                                            );
                                            state.notify("info", format!("Listener moved to {addr}"));
                                        }
                                        Err(e) => {
                                            state.notify(
                                                "error",
                                                format!(
                                                    "Failed binding {}:{}: {e}; restoring {old_bind_ip}:{old_port}",
                                                    new_cfg.bind_ip, new_cfg.listen_port
                                                ),
                                            );
                                            new_cfg.bind_ip = old_bind_ip.clone();
                                            new_cfg.listen_port = old_port;
                                            let (fallback_tx, fallback_rx) = watch::channel(false);
                                            match state
                                                .net
                                                .start_listener_on(&old_bind_ip, old_port, fallback_rx)
                                                .await
                                            {
                                                Ok((addr, task)) => {
                                                    shut_tx = fallback_tx;
                                                    listener_task = task;
                                                    state.actual_listen_port = addr.port();
                                                }
                                                Err(restore_err) => {
                                                    shut_tx = fallback_tx;
                                                    listener_task = tokio::spawn(async {});
                                                    tracing::error!(error = %restore_err, "failed restoring previous listener");
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            state.handle_command(EngineCommand::UpdateConfig(new_cfg));
                        } else {
                            state.handle_command(cmd);
                        }
                    }
                    Some(nev) = incoming_events.recv() => {
                        state.handle_network_event(nev);
                    }
                    Ok(peers) = disc_rx.recv() => {
                        state.discovered_peers = peers;
                        state.trigger_auto_connect();
                        state.emit_snapshot();
                    }
                    Some(iev) = async {
                        match capture_rx_opt.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        state.handle_input_event(iev);
                    }
                    _ = clip_tick.tick() => {
                        clip_poll_counter = clip_poll_counter.wrapping_add(1);
                        state.poll_local_clipboard(&mut last_clip_token, clip_poll_counter);
                    }
                    _ = supervisor_tick.tick() => {
                        // Detect sleep/wake jump (>4s gap on a 1s tick)
                        let now_wall = SystemTime::now();
                        let jumped = now_wall
                            .duration_since(last_wall)
                            .map(|d| d > Duration::from_secs(4))
                            .unwrap_or(true);
                        last_wall = now_wall;
                        if jumped {
                            tracing::info!("system wake detected — releasing grabs, refreshing monitors & mDNS");
                            state.emergency_release();
                            state.refresh_local_monitors();
                            let (name, port, pair_open) = {
                                let cfg = state.config.lock().unwrap();
                                (cfg.device_name.clone(), state.actual_listen_port, state.net.pairing.current_pin().is_some())
                            };
                            let _ = state.discovery.advertise(&name, port, pair_open);
                            state.reconnect_backoff.clear();
                        }
                        state.clipboard_offers.retain(|_, offer| offer.sent_at.elapsed() < Duration::from_secs(10));
                        state.clipboard_coord.lock().unwrap().expire_transfers();
                        state.pending_prompts.retain(|_, prompt| !prompt.responder.is_closed());
                        state.trigger_auto_connect();
                    }
                }
            }
        });

        Ok((handle, headless_handles))
    }
}

impl EngineState {
    fn snapshot(&self) -> ClusterSnapshot {
        let cfg = self.config.lock().unwrap().clone();
        let trusted = self.net.trust_store.list();

        let peers: Vec<PeerView> = trusted
            .iter()
            .map(|tp| {
                let live = self.connected_peers.get(&tp.device_id);
                PeerView {
                    device_id: tp.device_id.clone(),
                    name: tp.name.clone(),
                    display_name: tp.display_name().to_string(),
                    os: tp.os,
                    arch: tp.arch,
                    enabled: tp.enabled,
                    connected: live.is_some(),
                    latency_ms: live.map(|l| l.latency_ms).unwrap_or(0),
                    addr: live
                        .map(|l| l.addr.to_string())
                        .or_else(|| tp.last_addrs.first().map(|a| a.to_string())),
                    monitors: live.map(|l| l.monitors.clone()).unwrap_or_default(),
                    capabilities: live
                        .map(|peer| peer.capabilities.clone())
                        .unwrap_or_default(),
                }
            })
            .collect();

        // Filter mDNS list to devices not already paired (or show pairing state)
        let discovered: Vec<DiscoveredPeer> = self
            .discovered_peers
            .iter()
            .filter(|d| self.net.trust_store.get(&d.device_id).is_none())
            .cloned()
            .collect();

        let topology = self.build_topology();
        let pending_pair_requests = self
            .pending_prompts
            .values()
            .map(|p| p.view.clone())
            .collect();

        ClusterSnapshot {
            local: LocalDeviceView {
                device_id: self.local_id.clone(),
                name: cfg.device_name.clone(),
                os: OsKind::current(),
                arch: mf_protocol::ArchKind::current(),
                listen_port: self.actual_listen_port,
                local_ips: local_ip_addresses().into_iter().map(|ip| ip.to_string()).collect(),
                monitors: self.local_monitors.clone(),
                permissions: self.permissions.clone(),
            },
            sharing_enabled: cfg.sharing_enabled,
            active_controller_epoch: self.controller_epoch,
            active_controller: self.active_controller.clone(),
            focused_device: self.focused_device.clone(),
            is_grabbing: self
                .capture_ctrl
                .as_ref()
                .is_some_and(|c| c.is_grabbing()),
            peers,
            discovered,
            pairing: self.net.pairing.status(),
            pending_pair_requests,
            topology,
            config: cfg,
        }
    }

    fn emit_snapshot(&self) {
        let _ = self.events_tx.send(EngineEvent::Snapshot(self.snapshot()));
    }

    fn notify(&self, level: &str, message: impl Into<String>) {
        let _ = self.events_tx.send(EngineEvent::Notification {
            level: level.into(),
            message: message.into(),
        });
    }

    fn build_topology(&self) -> ClusterTopology {
        let cfg = self.config.lock().unwrap();
        let mut nodes = Vec::new();
        let local_placement = cfg
            .placements
            .iter()
            .find(|p| p.device_id == self.local_id)
            .cloned()
            .unwrap_or(DevicePlacement {
                device_id: self.local_id.clone(),
                x: 0,
                y: 0,
                enabled_edges: EdgeMask::default(),
            });
        nodes.push(DeviceTopology {
            device_id: self.local_id.clone(),
            name: cfg.device_name.clone(),
            monitors: self.local_monitors.clone(),
            placement: local_placement,
            enabled: true,
        });

        for tp in self.net.trust_store.list() {
            let live = self.connected_peers.get(&tp.device_id);
            let mons = live
                .map(|p| p.monitors.clone())
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| vec![crate::input::default_fallback_monitor()]);
            let placement = cfg
                .placements
                .iter()
                .find(|p| p.device_id == tp.device_id)
                .cloned()
                .unwrap_or(DevicePlacement {
                    device_id: tp.device_id.clone(),
                    x: 1920,
                    y: 0,
                    enabled_edges: EdgeMask::default(),
                });
            let disp_name = tp.display_name().to_string();
            nodes.push(DeviceTopology {
                device_id: tp.device_id,
                name: disp_name,
                monitors: mons,
                placement,
                enabled: tp.enabled && live.is_some(),
            });
        }
        ClusterTopology::new(nodes, cfg.boundary_mode)
    }

    fn ensure_placement_for(&mut self, id: &DeviceId, monitors: &[Monitor]) {
        let topo = self.build_topology();
        let mut cfg = self.config.lock().unwrap();
        if cfg.placements.iter().any(|p| &p.device_id == id) {
            return;
        }
        // Auto-place immediately to the right of all existing screens.
        let max_right = topo
            .devices
            .iter()
            .filter(|d| &d.device_id != id)
            .filter_map(|d| topo.device_bounds(&d.device_id))
            .map(|r| r.right())
            .max()
            .unwrap_or(1440);
        let _ = monitors;
        cfg.placements.push(DevicePlacement {
            device_id: id.clone(),
            x: max_right,
            y: 0,
            enabled_edges: EdgeMask::default(),
        });
        let _ = cfg.save(&self.config_path);
    }

    fn handle_command(&mut self, cmd: EngineCommand) {
        match cmd {
            EngineCommand::GetSnapshot(reply) => {
                let _ = reply.send(self.snapshot());
            }
            EngineCommand::OpenPairingWindow { custom_pin, reply } => {
                let res = self
                    .net
                    .pairing
                    .open_window(custom_pin, Duration::from_secs(120))
                    .map(|_| self.net.pairing.status());
                if res.is_ok() {
                    let (name, port) = {
                        let c = self.config.lock().unwrap();
                        (c.device_name.clone(), self.actual_listen_port)
                    };
                    let _ = self.discovery.advertise(&name, port, true);
                }
                let _ = reply.send(res);
                self.emit_snapshot();
            }
            EngineCommand::ClosePairingWindow => {
                self.net.pairing.close_window();
                let (name, port) = {
                    let c = self.config.lock().unwrap();
                    (c.device_name.clone(), self.actual_listen_port)
                };
                let _ = self.discovery.advertise(&name, port, false);
                self.emit_snapshot();
            }
            EngineCommand::RespondPairRequest { request_id, accept } => {
                if let Some(entry) = self.pending_prompts.remove(&request_id) {
                    let _ = entry.responder.send(accept);
                }
                self.emit_snapshot();
            }
            EngineCommand::PairWithAddress {
                addr,
                expected_id,
                pin,
                reply,
            } => {
                let net = self.net.clone();
                let cmd_tx_dummy = self.events_tx.clone();
                tokio::spawn(async move {
                    let res = net.pair_with_addr(addr, expected_id, &pin).await;
                    match res {
                        Ok(trusted) => {
                            let _ = net.connect_trusted_peer(trusted.device_id, addr).await;
                            let _ = reply.send(Ok(()));
                        }
                        Err(e) => {
                            let _ = cmd_tx_dummy.send(EngineEvent::Notification {
                                level: "error".into(),
                                message: format!("Pairing failed: {e}"),
                            });
                            let _ = reply.send(Err(e));
                        }
                    }
                });
            }
            EngineCommand::ConnectAddress {
                peer_id,
                addr,
                reply,
            } => {
                let net = self.net.clone();
                tokio::spawn(async move {
                    let res = net.connect_trusted_peer(peer_id, addr).await;
                    let _ = reply.send(res);
                });
            }
            EngineCommand::DisconnectPeer(id) => {
                self.routing_topology = None;
                if self.focused_device == id {
                    self.release_focus_to_local();
                }
                self.net.disconnect_peer(&id, "disconnected by user");
                self.emit_snapshot();
            }
            EngineCommand::RenamePeer { device_id, alias } => {
                if device_id == self.local_id {
                    if let Some(new_name) = alias.filter(|s| !s.trim().is_empty()) {
                        let port = self.actual_listen_port;
                        let pair_open = self.net.pairing.current_pin().is_some();
                        {
                            let mut c = self.config.lock().unwrap();
                            c.device_name = new_name.clone();
                            let _ = c.save(&self.config_path);
                        }
                        self.net.update_local_state(|s| s.name = new_name.clone());
                        let _ = self.discovery.advertise(&new_name, port, pair_open);
                    }
                } else {
                    let _ = self.net.trust_store.rename(&device_id, alias);
                }
                self.emit_snapshot();
            }
            EngineCommand::SetPeerEnabled { device_id, enabled } => {
                self.routing_topology = None;
                let _ = self.net.trust_store.set_enabled(&device_id, enabled);
                if !enabled {
                    if self.focused_device == device_id {
                        self.release_focus_to_local();
                    }
                    self.net.disconnect_peer(&device_id, "disabled by user");
                }
                self.emit_snapshot();
            }
            EngineCommand::RevokePeer(device_id) => {
                self.routing_topology = None;
                if self.focused_device == device_id {
                    self.release_focus_to_local();
                }
                self.net.disconnect_peer(&device_id, "device revoked");
                let _ = self.net.trust_store.revoke(&device_id);
                {
                    let mut c = self.config.lock().unwrap();
                    c.placements.retain(|p| p.device_id != device_id);
                    let _ = c.save(&self.config_path);
                }
                self.emit_snapshot();
            }
            EngineCommand::SetController(target) => {
                self.switch_controller_to(target);
                self.emit_snapshot();
            }
            EngineCommand::FocusDevice(target) => {
                self.focus_on_device(target);
                self.emit_snapshot();
            }
            EngineCommand::EmergencyRelease => {
                self.emergency_release();
                self.emit_snapshot();
            }
            EngineCommand::SetSharingEnabled(enabled) => {
                {
                    let mut c = self.config.lock().unwrap();
                    c.sharing_enabled = enabled;
                    let _ = c.save(&self.config_path);
                }
                if !enabled {
                    self.emergency_release();
                }
                self.publish_capabilities();
                self.emit_snapshot();
            }
            EngineCommand::UpdatePlacements {
                placements,
                boundary_mode,
            } => {
                if self.remote_routing.is_some() {
                    self.release_focus_to_local();
                }
                self.routing_topology = None;
                {
                    let mut c = self.config.lock().unwrap();
                    c.placements = placements;
                    c.boundary_mode = boundary_mode;
                    let _ = c.save(&self.config_path);
                }
                self.publish_layout(None);
                self.emit_snapshot();
            }
            EngineCommand::UpdateConfig(mut new_cfg) => {
                new_cfg.normalize_input_settings();
                self.routing_topology = None;
                let old_config = self.config.lock().unwrap().clone();
                if new_cfg.launch_on_startup != old_config.launch_on_startup {
                    if let Err(e) = autostart::set_launch_on_startup(new_cfg.launch_on_startup) {
                        self.notify("error", format!("Failed updating startup setting: {e}"));
                    }
                }
                {
                    let mut c = self.config.lock().unwrap();
                    *c = new_cfg.clone();
                    let _ = c.save(&self.config_path);
                }
                if !new_cfg.sharing_enabled {
                    self.emergency_release();
                } else if (old_config.mouse_sharing && !new_cfg.mouse_sharing)
                    || (old_config.keyboard_sharing && !new_cfg.keyboard_sharing)
                {
                    if self.remote_routing.is_some() {
                        self.release_focus_to_local();
                    }
                    if let Some(inj) = self.injector.as_mut() {
                        let _ = inj.release_all();
                    }
                }
                if old_config.clipboard != new_cfg.clipboard {
                    self.clipboard_offers.clear();
                    self.clipboard_coord.lock().unwrap().cancel_transfers();
                }
                if old_config.device_name != new_cfg.device_name {
                    let pairing = self.net.pairing.current_pin().is_some();
                    let _ = self.discovery.advertise(&new_cfg.device_name, self.actual_listen_port, pairing);
                }
                self.net.update_local_state(|s| s.name = new_cfg.device_name.clone());
                self.publish_capabilities();
                self.emit_snapshot();
            }
            EngineCommand::ClearClipboardCache => {
                self.clipboard_coord.lock().unwrap().clear_all_cache();
                self.notify("info", "Cleared ephemeral clipboard staging cache");
            }
            EngineCommand::RefreshMonitors => {
                self.refresh_local_monitors();
                self.emit_snapshot();
            }
            EngineCommand::OpenPermissionSettings(kind) => {
                let _ = open_permission_settings(&kind);
            }
            EngineCommand::Shutdown => {}
        }
    }

    fn refresh_local_monitors(&mut self) {
        self.routing_topology = None;
        let mons = enumerate_monitors();
        self.local_monitors = mons.clone();
        self.net
            .update_local_state(|s| s.monitors = mons.clone());
        self.net
            .broadcast_normal(&Message::MonitorsUpdated { monitors: mons });
    }

    fn handle_network_event(&mut self, ev: NetworkEvent) {
        match ev {
            NetworkEvent::PeerConnected(info) => {
                self.routing_topology = None;
                let pid = info.device_id.clone();
                self.ensure_placement_for(&pid, &info.monitors);
                let advertised_controller = info.active_controller.clone();
                self.connected_peers.insert(pid.clone(), info);
                if let Some((epoch, controller)) = advertised_controller {
                    // A connection may advertise its own ownership, never ownership
                    // on behalf of another host.
                    if controller == pid {
                        self.accept_controller(&pid, epoch, controller);
                    }
                }
                let preferred = self.config.lock().unwrap().preferred_controller.clone();
                if preferred.as_ref() == Some(&pid) && self.active_controller != pid {
                    self.switch_controller_to(pid.clone());
                }
                if self.active_controller == self.local_id {
                    self.net.send_high(
                        &pid,
                        Message::ControllerAck {
                            epoch: self.controller_epoch,
                            controller_id: self.local_id.clone(),
                        },
                    );
                    self.publish_layout(Some(&pid));
                }
                self.emit_snapshot();
            }
            NetworkEvent::PeerDisconnected { device_id, reason } => {
                self.routing_topology = None;
                self.connected_peers.remove(&device_id);
                self.clipboard_offers.retain(|(peer, _), _| peer != &device_id);
                self.clipboard_coord.lock().unwrap().remove_peer_transfers(&device_id);
                if self.active_controller == self.local_id && self.focused_device == device_id {
                    tracing::warn!(%device_id, %reason, "focused peer disconnected — returning control to local");
                    self.release_focus_to_local();
                }
                if self.active_controller == device_id {
                    // Reclaim controller locally if active controller went offline.
                    self.switch_controller_to(self.local_id.clone());
                }
                self.emit_snapshot();
            }
            NetworkEvent::LatencyUpdated {
                device_id,
                latency_ms,
            } => {
                if let Some(p) = self.connected_peers.get_mut(&device_id) {
                    p.latency_ms = latency_ms;
                }
                self.emit_snapshot();
            }
            NetworkEvent::IncomingPairRequest(prompt) => {
                let req_id = self.next_prompt_id;
                self.next_prompt_id += 1;
                let view = PendingPairView {
                    request_id: req_id,
                    device_id: prompt.device_id,
                    name: prompt.name,
                    os: prompt.os,
                    addr: prompt.addr.to_string(),
                    pin: prompt.pin,
                };
                self.pending_prompts.insert(
                    req_id,
                    PendingPromptEntry {
                        view: view.clone(),
                        responder: prompt.responder,
                    },
                );
                let _ = self.events_tx.send(EngineEvent::IncomingPair(view));
                self.emit_snapshot();
            }
            NetworkEvent::ControlMessage { from, msg } => {
                self.handle_control_message(from, msg);
            }
            NetworkEvent::DataChunk { from, chunk } => {
                self.handle_data_chunk(from, chunk);
            }
        }
    }

    fn handle_control_message(&mut self, from: DeviceId, msg: Message) {
        if !self.connected_peers.contains_key(&from)
            || !self.net.trust_store.is_trusted_and_enabled(&from)
        {
            return;
        }
        match msg {
            Message::MonitorsUpdated { monitors } => {
                self.routing_topology = None;
                if let Some(p) = self.connected_peers.get_mut(&from) {
                    p.monitors = monitors;
                }
                self.emit_snapshot();
            }
            Message::CapabilitiesUpdated { capabilities } => {
                self.routing_topology = None;
                let can_inject = capabilities.can_inject;
                if let Some(p) = self.connected_peers.get_mut(&from) {
                    p.capabilities = capabilities;
                }
                if !can_inject && self.active_controller == self.local_id && self.focused_device == from {
                    self.release_focus_to_local();
                }
                self.emit_snapshot();
            }
            Message::LayoutSync {
                epoch,
                placements,
                boundary_mode,
            } => {
                if from == self.active_controller && epoch == self.controller_epoch {
                    self.routing_topology = None;
                    let mut c = self.config.lock().unwrap();
                    c.placements = placements;
                    c.boundary_mode = boundary_mode;
                    let _ = c.save(&self.config_path);
                    drop(c);
                    self.emit_snapshot();
                }
            }
            Message::ClaimController { epoch, controller_id } => {
                self.accept_controller(&from, epoch, controller_id);
            }
            Message::ControllerAck { epoch, controller_id } => {
                if from == controller_id {
                    self.accept_controller(&from, epoch, controller_id);
                }
            }
            Message::FocusChange { epoch, controller_id, target_device } => {
                if self.is_remote_controller(&from)
                    && from == controller_id
                    && epoch == self.controller_epoch
                {
                    if target_device != self.local_id {
                        self.stop_receiving_input();
                    }
                    self.focused_device = target_device;
                    self.emit_snapshot();
                }
            }
            Message::Enter { x, y } => {
                if !self.is_remote_controller(&from) {
                    return;
                }
                let (enabled, mouse_sharing) = {
                    let cfg = self.config.lock().unwrap();
                    (cfg.sharing_enabled, cfg.mouse_sharing)
                };
                if !enabled {
                    return;
                }
                self.focused_device = self.local_id.clone();
                self.receiving_input = true;
                if mouse_sharing {
                    if let Some(inj) = self.injector.as_mut() {
                        let _ = inj.warp_cursor(x, y);
                    }
                }
                self.emit_snapshot();
            }
            Message::Leave | Message::ReleaseAllInput => {
                if self.is_remote_controller(&from) {
                    self.stop_receiving_input();
                }
            }
            Message::PointerMoveAbs { x, y, dx, dy } => {
                if !self.receives_remote_mouse(&from) {
                    return;
                }
                if let Some(inj) = self.injector.as_mut() {
                    let _ = inj.inject_pointer_abs(x, y, dx, dy);
                }
            }
            Message::PointerMoveRel { dx, dy } => {
                if !self.receives_remote_mouse(&from) {
                    return;
                }
                if let Some(inj) = self.injector.as_mut() {
                    let _ = inj.inject_pointer_rel(dx, dy);
                }
            }
            Message::MouseButton { button, pressed } => {
                if !self.receives_remote_mouse(&from) {
                    return;
                }
                if let Some(inj) = self.injector.as_mut() {
                    let _ = inj.inject_button(button, pressed);
                }
            }
            Message::Scroll { dx, dy, continuous } => {
                if !self.receives_remote_mouse(&from) || !dx.is_finite() || !dy.is_finite() {
                    return;
                }
                if let Some(inj) = self.injector.as_mut() {
                    let _ = inj.inject_scroll(dx, dy, continuous);
                }
            }
            Message::KeyEvent {
                key,
                pressed,
                text,
                modifiers,
            } => {
                let cfg = self.config.lock().unwrap();
                if !self.receives_remote_input(&from) || !cfg.sharing_enabled || !cfg.keyboard_sharing {
                    return;
                }
                drop(cfg);
                if let Some(inj) = self.injector.as_mut() {
                    let _ = inj.inject_key(key, pressed, text.as_deref(), modifiers);
                }
            }
            Message::LocalCursorSync { x, y } => {
                // Controlled device moved its own physical mouse -> keep controller virtual
                // cursor aligned without jumping!
                if self.active_controller == self.local_id && self.focused_device == from {
                    let topo = self.build_topology();
                    if let Some((cx, cy)) = topo.os_to_canvas(&from, x, y) {
                        if let Some(st) = self.remote_routing.as_mut() {
                            if st.focused_device == from {
                                st.canvas_x = cx;
                                st.canvas_y = cy;
                            }
                        }
                    }
                }
            }
            Message::ClipboardText {
                seq,
                origin,
                sha256,
                plain,
                html,
                rtf,
            } => {
                if origin != from {
                    return;
                }
                let clip_cfg = self.config.lock().unwrap().clipboard.clone();
                let maybe_payload = self.clipboard_coord.lock().unwrap().on_remote_text(
                    seq, origin, sha256, plain, html, rtf, &clip_cfg,
                );
                if let Some(payload) = maybe_payload {
                    if let Err(e) = self.clipboard_backend.lock().unwrap().write_snapshot(&payload) {
                        tracing::warn!(error = %e, "failed writing clipboard text");
                    }
                }
            }
            Message::ClipboardImageOffer {
                transfer_id,
                seq,
                origin,
                sha256,
                total_bytes,
                width,
                height,
            } => {
                if origin != from {
                    return;
                }
                let clip_cfg = self.config.lock().unwrap().clipboard.clone();
                let accepted = self
                    .clipboard_coord
                    .lock()
                    .unwrap()
                    .on_remote_image_offer(
                        transfer_id,
                        seq,
                        origin,
                        sha256,
                        total_bytes,
                        width,
                        height,
                        &clip_cfg,
                    );
                self.net.send_normal(
                    &from,
                    Message::TransferAck {
                        transfer_id,
                        accepted,
                        reason: if accepted {
                            None
                        } else {
                            Some("rejected by clipboard policy or stale".into())
                        },
                    },
                );
            }
            Message::ClipboardFilesOffer {
                transfer_id,
                seq,
                origin,
                sha256,
                total_bytes,
                entries,
            } => {
                if origin != from {
                    return;
                }
                let clip_cfg = self.config.lock().unwrap().clipboard.clone();
                let res = self.clipboard_coord.lock().unwrap().on_remote_files_offer(
                    transfer_id,
                    seq,
                    origin,
                    sha256,
                    total_bytes,
                    entries,
                    &clip_cfg,
                );
                let (accepted, reason) = match res {
                    Ok(FileOffer::AwaitingChunks) => (true, None),
                    Ok(FileOffer::Complete(payload)) => {
                        self.net.send_normal(&from, Message::TransferAck {
                            transfer_id, accepted: true, reason: None,
                        });
                        self.complete_clipboard_transfer(&from, transfer_id, &payload);
                        return;
                    }
                    Ok(FileOffer::Rejected) => (false, Some("rejected by clipboard policy or stale".into())),
                    Err(e) => (false, Some(e.to_string())),
                };
                self.net.send_normal(
                    &from,
                    Message::TransferAck {
                        transfer_id,
                        accepted,
                        reason,
                    },
                );
            }
            Message::TransferAck { transfer_id, accepted, .. } => {
                let Some(offer) = self.clipboard_offers.remove(&(from.clone(), transfer_id)) else {
                    return;
                };
                if !accepted || offer.sent_at.elapsed() >= Duration::from_secs(10) {
                    return;
                }
                let net = self.net.clone();
                tokio::spawn(async move {
                    let result = match offer.payload.as_ref() {
                        OutboundClipboard::Image(chunks) => {
                            stream_image_to_peer(&net, &from, chunks).await
                        }
                        OutboundClipboard::Files(sources) => {
                            stream_files_to_peer(&net, &from, transfer_id, sources).await
                        }
                    };
                    if let Err(error) = result {
                        tracing::debug!(%error, transfer_id, "clipboard transfer interrupted");
                    }
                });
            }
            Message::TransferComplete { transfer_id, ok: false, error } => {
                tracing::debug!(peer = %from.short(), transfer_id, ?error, "peer could not install clipboard transfer");
            }
            _ => {}
        }
    }

    fn handle_data_chunk(&mut self, from: DeviceId, chunk: BinaryChunk) {
        if !self.connected_peers.contains_key(&from)
            || !self.net.trust_store.is_trusted_and_enabled(&from)
        {
            return;
        }
        let tid = chunk.transfer_id;
        let res = self.clipboard_coord.lock().unwrap().on_data_chunk(from.clone(), chunk);
        match res {
            Ok(Some(payload)) => self.complete_clipboard_transfer(&from, tid, &payload),
            Ok(None) => {}
            Err(e) => self.send_transfer_result(&from, tid, Err(e)),
        }
    }

    fn complete_clipboard_transfer(&self, from: &DeviceId, transfer_id: u64, payload: &ClipboardPayload) {
        let result = self.clipboard_backend.lock().unwrap().write_snapshot(payload);
        if matches!(payload, ClipboardPayload::Files { .. }) {
            self.clipboard_coord.lock().unwrap().finish_staged_files(result.is_ok());
        }
        self.send_transfer_result(from, transfer_id, result);
    }

    fn send_transfer_result(&self, from: &DeviceId, transfer_id: u64, result: Result<()>) {
        if let Err(e) = &result {
            tracing::warn!(error = %e, transfer_id, "clipboard transfer failed");
        }
        self.net.send_normal(from, Message::TransferComplete {
            transfer_id,
            ok: result.is_ok(),
            error: result.err().map(|e| e.to_string()),
        });
    }

    fn publish_capabilities(&self) {
        let cfg = self.config.lock().unwrap();
        let capabilities = PeerCapabilities {
            can_capture: self.permissions.can_capture,
            can_inject: self.permissions.can_inject && cfg.sharing_enabled,
            clipboard_text: cfg.clipboard.enabled && cfg.clipboard.sync_text,
            clipboard_image: cfg.clipboard.enabled && cfg.clipboard.sync_images,
            clipboard_files: cfg.clipboard.enabled && cfg.clipboard.sync_files,
            wayland_session: self.permissions.session_type == "wayland",
            status_note: self.permissions.action_hint.clone(),
        };
        self.net.update_local_state(|state| state.capabilities = capabilities.clone());
        self.net.broadcast_high(&Message::CapabilitiesUpdated { capabilities });
    }

    fn publish_layout(&self, peer: Option<&DeviceId>) {
        if self.active_controller != self.local_id {
            return;
        }
        let cfg = self.config.lock().unwrap();
        let layout = Message::LayoutSync {
            epoch: self.controller_epoch,
            placements: cfg.placements.clone(),
            boundary_mode: cfg.boundary_mode,
        };
        match peer {
            Some(id) => { self.net.send_high(id, layout); }
            None => self.net.broadcast_high(&layout),
        }
    }

    fn accept_controller(&mut self, from: &DeviceId, epoch: u64, controller: DeviceId) {
        if from != &controller && from != &self.active_controller
            || (controller != self.local_id && !self.connected_peers.contains_key(&controller))
            || !self.config.lock().unwrap().allow_remote_claim_controller
            || (epoch, &controller) <= (self.controller_epoch, &self.active_controller)
            || epoch == u64::MAX
        {
            return;
        }
        self.apply_controller(epoch, controller);
        self.publish_layout(None);
        self.emit_snapshot();
    }

    fn apply_controller(&mut self, epoch: u64, controller: DeviceId) {
        if self.remote_routing.is_some() {
            self.release_focus_to_local();
        }
        self.stop_receiving_input();
        self.controller_epoch = epoch;
        self.active_controller = controller.clone();
        self.focused_device = controller.clone();
        self.net.update_local_state(|s| s.active_controller = Some((epoch, controller)));
    }

    fn is_remote_controller(&self, from: &DeviceId) -> bool {
        from == &self.active_controller && from != &self.local_id
    }

    fn stop_receiving_input(&mut self) {
        if std::mem::take(&mut self.receiving_input) {
            if let Some(inj) = self.injector.as_mut() {
                let _ = inj.release_all();
            }
        }
    }

    fn receives_remote_input(&self, from: &DeviceId) -> bool {
        self.receiving_input && self.is_remote_controller(from) && self.focused_device == self.local_id
    }

    fn receives_remote_mouse(&self, from: &DeviceId) -> bool {
        let cfg = self.config.lock().unwrap();
        self.receives_remote_input(from) && cfg.sharing_enabled && cfg.mouse_sharing
    }

    fn handle_input_event(&mut self, ev: InputEvent) {
        if matches!(ev, InputEvent::MonitorsChanged) {
            self.refresh_local_monitors();
            self.emit_snapshot();
            return;
        }
        if matches!(ev, InputEvent::CaptureLost) {
            if self.active_controller == self.local_id
                && self.focused_device != self.local_id
                && !self.capture_ctrl.as_ref().is_some_and(|ctrl| ctrl.is_grabbing())
            {
                self.emergency_cooldown_until = Some(Instant::now() + Duration::from_secs(1));
                self.local_resistance.reset();
                self.release_focus_to_local();
                self.notify("warning", "Remote input ended when this computer took back the cursor.");
                self.emit_snapshot();
            }
            return;
        }

        // 1. Check global shortcuts on key press!
        if let InputEvent::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } = &ev
        {
            let shortcuts = self.config.lock().unwrap().shortcuts.clone();
            if shortcuts.emergency_release.matches(*key, *modifiers) {
                tracing::warn!("Emergency release shortcut triggered");
                self.emergency_release();
                self.emit_snapshot();
                return;
            }
            if shortcuts.toggle_sharing.matches(*key, *modifiers) {
                let next = !self.config.lock().unwrap().sharing_enabled;
                self.handle_command(EngineCommand::SetSharingEnabled(next));
                return;
            }
            if shortcuts.claim_controller.matches(*key, *modifiers) {
                self.switch_controller_to(self.local_id.clone());
                self.emit_snapshot();
                return;
            }
            if shortcuts.cycle_screen.matches(*key, *modifiers) {
                if self.active_controller != self.local_id {
                    self.switch_controller_to(self.local_id.clone());
                }
                self.cycle_focused_screen();
                self.emit_snapshot();
                return;
            }
        }

        let (mouse_sharing, keyboard_sharing, sensitivity, invert_scroll, scroll_speed, modifier_mapping) = {
            let cfg = self.config.lock().unwrap();
            if !cfg.sharing_enabled {
                return;
            }
            (
                cfg.mouse_sharing,
                cfg.keyboard_sharing,
                cfg.sensitivity.clone(),
                cfg.invert_remote_scroll,
                cfg.scroll_speed,
                cfg.modifier_mapping,
            )
        };

        // If we are NOT the active controller, report local physical mouse activity
        // to the active controller (rate-limited) so its virtual pointer stays synced!
        if self.active_controller != self.local_id {
            if let InputEvent::LocalPointerMove { x, y, .. } = ev {
                if self.focused_device == self.local_id
                    && self.last_local_sync_sent.elapsed() >= Duration::from_millis(50)
                {
                    self.last_local_sync_sent = Instant::now();
                    self.net.send_high(
                        &self.active_controller,
                        Message::LocalCursorSync { x, y },
                    );
                }
            }
            return;
        }

        if matches!(ev, InputEvent::LocalPointerMove { .. } | InputEvent::RemotePointerDelta { .. })
            && self.routing_topology.is_none()
        {
            let mut topo = self.build_topology();
            for device in &mut topo.devices {
                if device.device_id != self.local_id {
                    device.enabled &= self
                        .connected_peers
                        .get(&device.device_id)
                        .is_some_and(|peer| peer.capabilities.can_inject);
                }
            }
            self.routing_topology = Some(topo.prepare_pointer_routing());
        }
        let now_ms = self.started_at.elapsed().as_millis() as u64;

        // 2. Active controller on local screen -> check automatic edge crossing!
        if self.focused_device == self.local_id {
            if let (InputEvent::LocalPointerMove { x, y, dx, dy }, Some(topo)) =
                (ev, &self.routing_topology)
            {
                if !mouse_sharing {
                    return;
                }
                if self
                    .emergency_cooldown_until
                    .is_some_and(|t| Instant::now() < t)
                {
                    return;
                }
                if let Some(StepOutcome::Crossed {
                    target_device,
                    os_x,
                    os_y,
                    canvas_x,
                    canvas_y,
                }) = topo.check_local_edge_crossing(
                    &self.local_id,
                    x,
                    y,
                    dx,
                    dy,
                    now_ms,
                    &mut self.local_resistance,
                    &sensitivity,
                ) {
                    self.enter_remote_device(target_device, os_x, os_y, canvas_x, canvas_y);
                    self.emit_snapshot();
                }
            }
            return;
        }

        // 3. Active controller driving a REMOTE screen!
        if !self.capture_ctrl.as_ref().is_some_and(|ctrl| ctrl.is_grabbing()) {
            return;
        }
        let target = &self.focused_device;
        match ev {
            InputEvent::RemotePointerDelta { dx, dy } => {
                if !mouse_sharing {
                    return;
                }
                let (Some(st), Some(topo)) = (self.remote_routing.as_mut(), &self.routing_topology)
                else {
                    return;
                };
                if let Some(outcome) = topo.step_remote(st, dx, dy, now_ms, &sensitivity) {
                    match outcome {
                        StepOutcome::Stay { os_x, os_y } => {
                            self.net.send_high(
                                target,
                                Message::PointerMoveAbs { x: os_x, y: os_y, dx, dy },
                            );
                        }
                        StepOutcome::Crossed {
                            target_device,
                            os_x,
                            os_y,
                            canvas_x,
                            canvas_y,
                        } => {
                            let target = target.clone();
                            self.release_remote_held_on(&target);
                            self.net.send_high(&target, Message::Leave);
                            if target_device == self.local_id {
                                self.focused_device = self.local_id.clone();
                                self.remote_routing = None;
                                if let Some(ctrl) = &self.capture_ctrl {
                                    ctrl.set_grabbing(false, Some((os_x, os_y)));
                                }
                                self.net.broadcast_high(&Message::FocusChange {
                                    epoch: self.controller_epoch,
                                    controller_id: self.local_id.clone(),
                                    target_device: self.local_id.clone(),
                                });
                            } else {
                                self.enter_remote_device(
                                    target_device,
                                    os_x,
                                    os_y,
                                    canvas_x,
                                    canvas_y,
                                );
                            }
                            self.emit_snapshot();
                        }
                    }
                }
            }
            InputEvent::MouseButton { button, pressed } => {
                if mouse_sharing {
                    self.remote_held.record_button(button, pressed);
                    self.net
                        .send_high(target, Message::MouseButton { button, pressed });
                }
            }
            InputEvent::Scroll { dx, dy, continuous } => {
                if mouse_sharing && dx.is_finite() && dy.is_finite() {
                    let sign = if invert_scroll { -1.0 } else { 1.0 };
                    let speed = scroll_speed.clamp(0.1, 5.0) * sign;
                    let (dx, dy) = (dx * speed, dy * speed);
                    if dx.is_finite() && dy.is_finite() {
                        self.net.send_high(target, Message::Scroll { dx, dy, continuous });
                    }
                }
            }
            InputEvent::Key {
                key,
                pressed,
                text,
                modifiers,
            } => {
                if keyboard_sharing {
                    let target_os = self
                        .connected_peers
                        .get(target)
                        .map(|p| p.os)
                        .unwrap_or(OsKind::Other);
                    let (mapped_key, mapped_mods) = remap_key_for_target(
                        key,
                        modifiers,
                        OsKind::current(),
                        target_os,
                        modifier_mapping,
                    );
                    self.remote_held.record_key(mapped_key, pressed);
                    self.net.send_high(
                        target,
                        Message::KeyEvent {
                            key: mapped_key,
                            pressed,
                            text,
                            modifiers: mapped_mods,
                        },
                    );
                }
            }
            _ => {}
        }
    }

    fn can_route_to(&self, target: &DeviceId) -> bool {
        self.net.trust_store.is_trusted_and_enabled(target)
            && self.net.is_connected(target)
            && self.connected_peers.get(target).is_some_and(|peer| peer.capabilities.can_inject)
    }

    fn enter_remote_device(
        &mut self,
        target: DeviceId,
        os_x: i32,
        os_y: i32,
        canvas_x: f64,
        canvas_y: f64,
    ) {
        if !self.config.lock().unwrap().sharing_enabled
            || !self.permissions.can_capture || !self.can_route_to(&target)
        {
            return;
        }
        let Some(ctrl) = &self.capture_ctrl else {
            return;
        };
        ctrl.set_grabbing(true, None);
        if !ctrl.is_grabbing() {
            self.emergency_cooldown_until = Some(Instant::now() + Duration::from_secs(1));
            self.notify("warning", "Could not capture local input. Control stayed on this computer.");
            return;
        }
        self.focused_device = target.clone();
        self.remote_routing = Some(PointerRoutingState::new(target.clone(), canvas_x, canvas_y));
        self.net
            .send_high(&target, Message::Enter { x: os_x, y: os_y });
        self.net.broadcast_high(&Message::FocusChange {
            epoch: self.controller_epoch,
            controller_id: self.local_id.clone(),
            target_device: target,
        });
    }

    fn focus_on_device(&mut self, target: DeviceId) {
        if target != self.local_id {
            if !self.permissions.can_capture {
                self.notify("warning", "This computer needs input capture access before it can send keyboard and mouse input.");
                return;
            }
            if !self.can_route_to(&target) {
                self.notify("warning", "The destination cannot receive input. Check its connection and input permissions.");
                return;
            }
        }
        if self.active_controller != self.local_id {
            self.switch_controller_to(self.local_id.clone());
        }
        if target == self.local_id {
            self.release_focus_to_local();
            return;
        }
        if self.focused_device != self.local_id && self.focused_device != target {
            let old = self.focused_device.clone();
            self.release_remote_held_on(&old);
            self.net.send_high(&old, Message::Leave);
        }
        let topo = self.build_topology();
        let (cx, cy, ox, oy) = if let Some(b) = topo.device_bounds(&target) {
            let cx = b.x as f64 + b.width as f64 / 2.0;
            let cy = b.y as f64 + b.height as f64 / 2.0;
            let (ox, oy) = topo.canvas_to_os(&target, cx, cy).unwrap_or((100, 100));
            (cx, cy, ox, oy)
        } else {
            (100.0, 100.0, 100, 100)
        };
        self.enter_remote_device(target, ox, oy, cx, cy);
    }

    fn cycle_focused_screen(&mut self) {
        let mut ring = vec![self.local_id.clone()];
        let mut peer_ids: Vec<DeviceId> = self
            .connected_peers
            .keys()
            .filter(|id| self.can_route_to(id))
            .cloned()
            .collect();
        peer_ids.sort();
        ring.extend(peer_ids);
        if ring.len() <= 1 {
            return;
        }
        let idx = ring
            .iter()
            .position(|id| id == &self.focused_device)
            .unwrap_or(0);
        let next = ring[(idx + 1) % ring.len()].clone();
        self.focus_on_device(next);
    }

    fn switch_controller_to(&mut self, new_controller: DeviceId) {
        if new_controller != self.local_id {
            if new_controller == self.active_controller || !self.net.is_connected(&new_controller)
                || !self.connected_peers.contains_key(&new_controller)
            {
                return;
            }
            if self.active_controller != self.local_id {
                // Establish our ownership before delegating it to another device.
                self.switch_controller_to(self.local_id.clone());
            }
        }
        let epoch = self.controller_epoch.saturating_add(1);
        self.apply_controller(epoch, new_controller.clone());
        self.net.broadcast_high(&Message::ClaimController { epoch, controller_id: new_controller });
        self.publish_layout(None);
    }

    fn release_focus_to_local(&mut self) {
        if self.remote_routing.is_some() && self.focused_device != self.local_id {
            let old = self.focused_device.clone();
            self.release_remote_held_on(&old);
            self.net.send_high(&old, Message::Leave);
        }
        self.stop_receiving_input();
        self.focused_device = self.local_id.clone();
        self.remote_routing = None;
        self.release_local_grab();
        if self.active_controller == self.local_id {
            self.net.broadcast_high(&Message::FocusChange {
                epoch: self.controller_epoch,
                controller_id: self.local_id.clone(),
                target_device: self.local_id.clone(),
            });
        }
    }

    fn release_local_grab(&self) {
        if let Some(ctrl) = &self.capture_ctrl {
            ctrl.set_grabbing(false, None);
        }
    }

    fn release_remote_held_on(&mut self, target: &DeviceId) {
        let (buttons, keys) = self.remote_held.drain_release_order();
        for b in buttons {
            self.net
                .send_high(target, Message::MouseButton { button: b, pressed: false });
        }
        for k in keys {
            self.net.send_high(
                target,
                Message::KeyEvent {
                    key: k,
                    pressed: false,
                    text: None,
                    modifiers: ModifierFlags::default(),
                },
            );
        }
        self.net.send_high(target, Message::ReleaseAllInput);
    }

    fn emergency_release(&mut self) {
        self.emergency_cooldown_until = Some(Instant::now() + Duration::from_millis(1000));
        self.local_resistance.reset();
        let was_receiving = self.receiving_input;
        self.release_focus_to_local();
        if !was_receiving {
            if let Some(inj) = self.injector.as_mut() {
                let _ = inj.release_all();
            }
        }
    }

    fn poll_local_clipboard(&mut self, last_token: &mut Option<u64>, tick_count: u32) {
        let clip_cfg = self.config.lock().unwrap().clipboard.clone();
        if !clip_cfg.enabled || self.connected_peers.is_empty() {
            return;
        }
        let payload = {
            let mut backend = self.clipboard_backend.lock().unwrap();
            if let Some(tok) = backend.change_token() {
                if *last_token == Some(tok) {
                    return;
                }
                *last_token = Some(tok);
            } else if tick_count % 2 != 0 {
                // Poll every 500ms when OS doesn't provide a cheap change token
                return;
            }
            match backend.read_snapshot() {
                Ok(Some(p)) => p,
                _ => return,
            }
        };

        let change = self
            .clipboard_coord
            .lock()
            .unwrap()
            .on_local_change(payload, &clip_cfg);
        let Some((seq, hash, payload)) = change else {
            return;
        };

        match payload {
            ClipboardPayload::Text { plain, html, rtf } => {
                self.net.broadcast_normal(&Message::ClipboardText {
                    seq,
                    origin: self.local_id.clone(),
                    sha256: hash,
                    plain,
                    html,
                    rtf,
                });
            }
            ClipboardPayload::Image {
                png_bytes,
                width,
                height,
            } => {
                let transfer_id = self.clipboard_coord.lock().unwrap().alloc_transfer_id();
                let offer = Message::ClipboardImageOffer {
                    transfer_id,
                    seq,
                    origin: self.local_id.clone(),
                    sha256: hash,
                    total_bytes: png_bytes.len() as u64,
                    width,
                    height,
                };
                let chunks = build_chunks_for_bytes(transfer_id, &png_bytes);
                self.offer_clipboard(transfer_id, &offer, OutboundClipboard::Image(chunks));
            }
            ClipboardPayload::Files { paths } => {
                let prepared = self
                    .clipboard_coord
                    .lock()
                    .unwrap()
                    .prepare_files_offer(seq, &paths, &clip_cfg);
                let Ok((offer, sources)) = prepared else {
                    return;
                };
                let Message::ClipboardFilesOffer { transfer_id, .. } = &offer else {
                    return;
                };
                self.offer_clipboard(*transfer_id, &offer, OutboundClipboard::Files(sources));
            }
        }
    }

    fn offer_clipboard(&mut self, transfer_id: u64, offer: &Message, payload: OutboundClipboard) {
        let payload = Arc::new(payload);
        let sent_at = Instant::now();
        for (id, peer) in &self.connected_peers {
            let supported = match payload.as_ref() {
                OutboundClipboard::Image(_) => peer.capabilities.clipboard_image,
                OutboundClipboard::Files(_) => peer.capabilities.clipboard_files,
            };
            if supported && self.net.send_normal(id, offer.clone()) {
                self.clipboard_offers.retain(|(peer, _), _| peer != id);
                self.clipboard_offers.insert(
                    (id.clone(), transfer_id),
                    PendingClipboardOffer { payload: payload.clone(), sent_at },
                );
            }
        }
    }

    fn trigger_auto_connect(&mut self) {
        let auto = self.config.lock().unwrap().auto_reconnect;
        if !auto {
            return;
        }
        let trusted = self.net.trust_store.list();
        for tp in trusted {
            if !tp.enabled || self.net.is_connected(&tp.device_id) {
                continue;
            }
            // Deterministic dial initiator avoids simultaneous connect churn (though transport
            // also tie-breaks), OR dial if we have a reachable address and backoff elapsed.
            let should_wait = self
                .reconnect_backoff
                .get(&tp.device_id)
                .is_some_and(|(until, _)| Instant::now() < *until);
            if should_wait {
                continue;
            }
            // Prefer mDNS-discovered address over cached `last_addrs`.
            let addr = self
                .discovered_peers
                .iter()
                .find(|d| d.device_id == tp.device_id)
                .and_then(|d| d.addrs.first().copied())
                .or_else(|| tp.last_addrs.first().copied());

            let Some(addr) = addr else {
                continue;
            };

            let attempts = self
                .reconnect_backoff
                .get(&tp.device_id)
                .map(|(_, a)| *a + 1)
                .unwrap_or(1);
            let delay_secs = (1u64 << attempts.min(4)).min(10);
            self.reconnect_backoff
                .insert(tp.device_id.clone(), (Instant::now() + Duration::from_secs(delay_secs), attempts));

            let net = self.net.clone();
            let pid = tp.device_id.clone();
            tokio::spawn(async move {
                let _ = net.connect_trusted_peer(pid, addr).await;
            });
        }
    }

    fn shutdown(&mut self) {
        self.emergency_release();
        if let Some(ctrl) = &self.capture_ctrl {
            ctrl.stop();
        }
        self.net.disconnect_all("application shutting down");
        self.discovery.shutdown();
        self.clipboard_coord.lock().unwrap().clear_all_cache();
    }
}

async fn stream_image_to_peer(net: &NetworkManager, peer: &DeviceId, chunks: &[BinaryChunk]) -> Result<()> {
    for chunk in chunks {
        net.send_data_chunk(peer, chunk.clone()).await?;
    }
    Ok(())
}

async fn stream_files_to_peer(
    net: &NetworkManager,
    peer_id: &DeviceId,
    transfer_id: u64,
    sources: &[(u32, PathBuf)],
) -> Result<()> {
    use tokio::io::AsyncReadExt;

    let mut buf = vec![0u8; CHUNK_SIZE];
    for (pos, (file_index, path)) in sources.iter().enumerate() {
        let is_last_file = pos + 1 == sources.len();
        let mut file = tokio::fs::File::open(path).await?;
        let size = file.metadata().await?.len();
        let mut offset = 0u64;
        loop {
            let remaining = (size - offset).min(CHUNK_SIZE as u64) as usize;
            file.read_exact(&mut buf[..remaining]).await?;
            let is_last_chunk = offset + remaining as u64 == size;
            net.send_data_chunk(peer_id, BinaryChunk {
                transfer_id,
                file_index: *file_index,
                offset,
                is_last: is_last_file && is_last_chunk,
                data: buf[..remaining].to_vec(),
            }).await?;
            offset += remaining as u64;
            if is_last_chunk {
                break;
            }
        }
    }
    Ok(())
}

struct SharedMemoryClipboardAdapter(Arc<Mutex<MemoryClipboard>>);

impl ClipboardBackend for SharedMemoryClipboardAdapter {
    fn change_token(&mut self) -> Option<u64> {
        self.0.lock().unwrap().change_token()
    }

    fn read_snapshot(&mut self) -> Result<Option<ClipboardPayload>> {
        self.0.lock().unwrap().read_snapshot()
    }

    fn write_snapshot(&mut self, payload: &ClipboardPayload) -> Result<()> {
        self.0.lock().unwrap().write_snapshot(payload)
    }
}
