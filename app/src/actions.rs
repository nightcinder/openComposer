//! What can be done to a Director, as typed async functions.
//!
//! Both the MCP server (`mcp.rs`) and the UI (`commands.rs`) call these, so a change
//! proposed from Claude Code, the in-app agent or a button in the app takes the same
//! path. Writes never touch the Director directly: they build [`Op`]s and hand them to
//! [`approvals::propose`].

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use c4::diff::{DiffOptions, diff};
use c4::director::ZigbeeQuery;
use c4::{Op, Project};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::approvals::{self, Approval, Status};
use crate::backups;
use crate::state::{App, AppError, AppResult};
use crate::views;

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct DirectorArg {
    /// Director id, name or host. Omit for the active Director.
    #[serde(default)]
    pub director: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// Text to match against item names, driver file names and room names.
    pub query: String,
    /// Restrict to one kind: site, building, floor, room, device, proxy, agent.
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ItemArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// Item id (from the overview or find_items).
    pub id: u32,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ConnectionsArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// Only this device (and its proxies).
    #[serde(default)]
    pub device: Option<u32>,
    /// Only connections of this class, e.g. HDMI, IR_OUT, STEREO, AUDIO_SELECTION.
    #[serde(default)]
    pub class: Option<String>,
    /// Only connections that are not connected to anything.
    #[serde(default)]
    pub unconnected_only: bool,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ProgrammingArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// Only events of this device or agent.
    #[serde(default)]
    pub device: Option<u32>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct VariablesArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// Only this item's variables (100001 is the project's own, the Variables agent).
    #[serde(default)]
    pub device: Option<u32>,
    /// Include variables drivers mark hidden.
    #[serde(default)]
    pub hidden: bool,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct SddpArgs {
    /// How long to listen, 1–15 seconds (default 4).
    #[serde(default)]
    pub seconds: Option<u64>,
    /// SDDP type pattern to search for (default `*`, everything).
    #[serde(default)]
    pub pattern: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ZigbeeArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// server, mesh, nodes or zaps
    pub query: ZigbeeQuery,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct DriverSearchArgs {
    /// Free text: manufacturer, model, driver name…
    #[serde(default)]
    pub text: String,
    /// Exact SDDP search type (from a discovered device) instead of text.
    #[serde(default)]
    pub search_type: Option<String>,
    /// Maximum results (default 20, max 100).
    #[serde(default)]
    pub rows: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CompareArgs {
    /// `live`, `live:<director>`, or `backup:<file name in the library>`.
    pub from: String,
    /// Same forms as `from`.
    pub to: String,
    /// Include runtime churn (variable values, online status, discovered IPs).
    #[serde(default)]
    pub runtime: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// A read-only c4soap method (must start with Get or Is), e.g. GetVariablesByDevice.
    pub method: String,
    /// Parameters by name; numbers are sent as number, booleans as bool, rest as string.
    #[serde(default)]
    pub params: serde_json::Map<String, Value>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProposeArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// The changes, applied in order as one approval.
    pub ops: Vec<Op>,
    /// One sentence shown to the person approving: why these changes.
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DriverArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// Driver file name, e.g. roku.c4z
    pub filename: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InstallDriverArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// Driver file name to install, e.g. sony_strdn840.c4z
    pub filename: String,
    /// Where to take the file from: `path:<absolute path on this computer>`,
    /// `backup:<file in the library>`, or `director:<another Director>`.
    pub from: String,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct IdentifyArgs {
    /// For an SDDP device: its **USN** — the `uuid` of the matching entry under `network_status`
    /// → `discovered` (format `<Type>-<Host>`, e.g. `openhc:speakerpoint-speakerpoint-000fff18b81b`).
    /// The Director resolves the USN to the dial address. Do NOT pass a bare IP here — the Director
    /// can't resolve it and the device stays offline (it's rejected before it reaches the Director).
    pub address: String,
    /// SDDP search type, e.g. Denon:AVR-X2100W (the discovered entry's `device_type`).
    pub search_type: String,
    /// 1 = IP/SDDP (default), 3 = Zigbee.
    #[serde(default)]
    pub address_type: Option<u32>,
    /// Network binding id; defaults to the driver's declared one (usually 6001).
    #[serde(default)]
    pub binding: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AddDriverArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// Room to put the device in.
    pub room: u32,
    /// Driver file name, e.g. receiver_Denon_AVR-X2100W_serial_ip.c4i
    pub filename: String,
    /// Name for the new device (defaults to the driver's name).
    #[serde(default)]
    pub name: Option<String>,
    /// Also identify it on the network in the same approval.
    #[serde(default)]
    pub identify: Option<IdentifyArgs>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ImportDriverArgs {
    /// Absolute path of a .c4z or .c4i on this computer.
    pub path: String,
}

#[derive(Debug, Default, Deserialize, JsonSchema, serde::Serialize)]
pub struct UiShowArgs {
    /// design, network, programming, agent, backups, activity or settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<String>,
    /// Select this item in the project tree (opens Design).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<u32>,
    /// Inspector tab: properties, connections, network, variables or events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab: Option<String>,
    /// Open the approvals drawer.
    #[serde(default)]
    pub approvals: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LoadBackupArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// File name in the backup library (see list_backups) or an absolute path.
    pub backup: String,
    #[serde(default)]
    pub reason: Option<String>,
}

pub fn list_directors(app: &App, connected: &[String]) -> Value {
    let c = app.config();
    json!({
        "active": c.active_director,
        "directors": c.directors.iter().map(|d| json!({
            "id": d.id, "name": d.name, "host": d.host, "mode": d.mode,
            "connected": connected.contains(&d.id),
        })).collect::<Vec<_>>(),
    })
}

pub async fn director_info(app: &Arc<App>, a: DirectorArg) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let saved = app.resolve_director(Some(&s.id))?;
    Ok(json!({ "id": s.id, "mode": saved.mode, "info": s.director.info }))
}

pub async fn overview(app: &Arc<App>, a: DirectorArg) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    Ok(views::overview(&s.snapshot(false).await?.project))
}

pub async fn tree(app: &Arc<App>, a: DirectorArg) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let snap = s.snapshot(false).await?;
    Ok(json!({ "tree": views::tree(&snap.project), "project": snap.project.name }))
}

pub async fn find_items(app: &Arc<App>, a: FindArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    Ok(views::find(&s.snapshot(false).await?.project, &a.query, a.kind.as_deref()))
}

pub async fn get_item(app: &Arc<App>, a: ItemArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let (snap, cat) = (s.snapshot(false).await?, s.catalog(false).await?);
    views::item(&snap.project, &cat, a.id).ok_or_else(|| AppError::Other(format!("no item #{} in this project", a.id)))
}

pub async fn connections(app: &Arc<App>, a: ConnectionsArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let (snap, cat) = (s.snapshot(false).await?, s.catalog(false).await?);
    Ok(views::connections(&snap.project, &cat, a.device, a.class.as_deref(), a.unconnected_only))
}

pub async fn programming(app: &Arc<App>, a: ProgrammingArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let (snap, cat) = (s.snapshot(false).await?, s.catalog(false).await?);
    Ok(views::programming(&snap.project, &cat, a.device))
}

pub async fn variables(app: &Arc<App>, a: VariablesArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let snap = s.snapshot(false).await?;
    Ok(views::variables(&snap.project, a.device, a.hidden))
}

/// What Director knows about the network: identified devices and everything it has
/// discovered, with discovered-but-unidentified devices called out.
pub async fn network(app: &Arc<App>, a: DirectorArg) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let snap = s.snapshot(false).await?;
    let p = &snap.project;
    let found = s.director.physical_devices().await?;
    let identified: Vec<Value> = p
        .network_bindings
        .iter()
        .map(|n| json!({ "device": { "id": n.device, "name": p.name_of(n.device), "path": p.path(n.device) },
            "address_type": n.address_type, "address": n.address, "uuid": n.uuid,
            "search_type": n.search_type, "status": n.status }))
        .collect();
    // Identified means bound to a device in the project — by its discovered id or, since some
    // devices report a different id to discovery than to their binding, by IP address.
    let bound: std::collections::HashSet<&str> = p
        .network_bindings
        .iter()
        .flat_map(|n| [n.uuid.as_str(), n.address.as_str()])
        .filter(|s| !s.is_empty())
        .collect();
    let unidentified: Vec<_> = found
        .iter()
        .filter(|d| !bound.contains(d.uuid.as_str()) && !bound.contains(d.address.as_str()))
        .filter(|d| !d.device_type.starts_with("c4:director"))
        .collect();
    Ok(json!({ "identified": identified, "discovered": found, "discovered_not_in_project": unidentified }))
}

pub async fn discover_sddp(a: SddpArgs) -> AppResult<Value> {
    let secs = a.seconds.unwrap_or(4).clamp(1, 15);
    let found = c4::sddp::discover(a.pattern.as_deref().unwrap_or("*"), Duration::from_secs(secs))
        .await
        .map_err(|e| AppError::Other(format!("SDDP discovery failed: {e}")))?;
    Ok(json!({ "devices": found }))
}

/// Look for a Composer Pro remote-support session on this computer and report the local
/// address its controller is reachable at through the relay. Read-only and side-effect-free:
/// it inspects this machine's own network interfaces for Composer's 10.123.x.y virtual adapter
/// and makes a plain TCP connection (no TLS handshake, no certificate) to see whether a
/// Director is listening. Add a reported `director_addr` as a Director to connect through it —
/// openComposer then talks to the controller as a standard client, exactly as Composer does.
pub async fn detect_sidecar() -> AppResult<Value> {
    let ifaces = if_addrs::get_if_addrs()
        .map_err(|e| AppError::Other(format!("couldn't read this computer's network interfaces: {e}")))?;
    let v4: Vec<(String, std::net::Ipv4Addr)> = ifaces
        .iter()
        .filter_map(|i| match i.ip() {
            std::net::IpAddr::V4(ip) => Some((i.name.clone(), ip)),
            std::net::IpAddr::V6(_) => None,
        })
        .collect();
    let candidates = c4::sidecar::candidates_from_ifaces(v4.iter().map(|(n, ip)| (n.as_str(), *ip)));
    // Probe each in parallel with a short timeout: a plain connect to the Director port.
    let mut set = tokio::task::JoinSet::new();
    for c in candidates {
        set.spawn(async move {
            let reachable = c4::sidecar::director_listening(&c.director_addr, Duration::from_millis(600)).await;
            let mut v = serde_json::to_value(&c).unwrap_or_default();
            v["reachable"] = json!(reachable);
            v
        });
    }
    let mut sessions = Vec::new();
    while let Some(Ok(v)) = set.join_next().await {
        sessions.push(v);
    }
    sessions.sort_by(|a, b| a["adapter_ip"].as_str().cmp(&b["adapter_ip"].as_str()));
    let any_reachable = sessions.iter().any(|s| s["reachable"] == json!(true));
    let note = if sessions.is_empty() {
        "No Composer remote-support relay found on this computer. Start a remote session in \
         Composer Pro on this PC, or forward the PC's 10.123.x.y:5021 to a local port here and \
         add 127.0.0.1:<port> as a Director."
    } else if any_reachable {
        "Add the director_addr of a reachable session as a Director (approve-each-write or \
         read-only as you like) and connect; its web API is derived from the same host."
    } else {
        "A Composer relay adapter is present but no Director answered on 5021 — the remote \
         session may be starting up or already closed."
    };
    Ok(json!({ "detected": !sessions.is_empty(), "any_reachable": any_reachable, "sessions": sessions, "note": note }))
}

pub async fn zigbee(app: &Arc<App>, a: ZigbeeArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    Ok(s.director.zigbee(a.query).await?)
}

pub async fn search_drivers(app: &Arc<App>, a: DriverSearchArgs) -> AppResult<Value> {
    let rows = a.rows.unwrap_or(20).clamp(1, 100);
    let r = c4::drivers::search(&app.http, &a.text, a.search_type.as_deref(), rows)
        .await
        .map_err(|e| AppError::Other(format!("driver database unreachable: {e}")))?;
    Ok(serde_json::to_value(r).unwrap_or_default())
}

pub fn list_backups(app: &App) -> Value {
    json!({ "backups": backups::list(app) })
}

/// Save the live project to the library, with the driver files it uses when the web
/// API is available. Only reads from the Director.
pub async fn backup_now(app: &Arc<App>, a: DirectorArg) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let saved = app.resolve_director(Some(&s.id))?;
    let snap = s.snapshot(true).await?;
    let mut drivers = std::collections::BTreeMap::new();
    let mut missing = Vec::new();
    let mut note = None;
    match app.broker(&s).await {
        Ok(b) => {
            for name in snap.project.drivers().into_iter().filter(|d| !c4::c4p::is_builtin_driver(d)) {
                match b.download_driver(&name).await {
                    Ok(Some(bytes)) => {
                        // Every backup also stocks the driver library for later installs.
                        let _ = crate::library::store(app, &name, &bytes);
                        drivers.insert(name, bytes);
                    }
                    _ => missing.push(name),
                }
            }
        }
        Err(e) => note = Some(format!("project only, no driver files: {e}")),
    }
    let path = backups::save(app, &saved, &s.director.info.version, &snap, "backup", drivers)?;
    let mut v = serde_json::to_value(backups::info(&path)?).unwrap_or_default();
    v["drivers_missing"] = json!(missing);
    v["note"] = json!(note);
    Ok(v)
}

pub async fn driver_status(app: &Arc<App>, a: DriverArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let b = app.broker(&s).await?;
    let info = b.driver_info(&a.filename).await.map_err(|e| AppError::Other(e.to_string()))?;
    Ok(json!({ "filename": a.filename, "installed": info.is_some(), "info": info }))
}

async fn driver_bytes(app: &Arc<App>, filename: &str, from: &str) -> AppResult<(Vec<u8>, String)> {
    if let Some(path) = from.strip_prefix("path:") {
        let p = std::path::PathBuf::from(path);
        if !p.is_absolute() {
            return Err(AppError::Other("path: needs an absolute path".into()));
        }
        let bytes = std::fs::read(&p).map_err(|e| AppError::Other(format!("can't read {path}: {e}")))?;
        return Ok((bytes, format!("file {path}")));
    }
    if let Some(file) = from.strip_prefix("backup:") {
        let path = backups::resolve(app, file)?;
        let mut b = c4::c4p::Backup::open(std::fs::File::open(&path).map_err(|e| AppError::Other(e.to_string()))?)
            .map_err(|e| AppError::Other(e.to_string()))?;
        let bytes = b
            .read(&format!("drivers/{filename}"))
            .map_err(|_| AppError::Other(format!("backup {file} doesn't contain {filename}")))?;
        return Ok((bytes, format!("backup {file}")));
    }
    if let Some(other) = from.strip_prefix("director:") {
        let s = app.session(Some(other)).await?;
        let b = app.broker(&s).await?;
        let bytes = b
            .download_driver(filename)
            .await
            .map_err(|e| AppError::Other(e.to_string()))?
            .ok_or_else(|| AppError::Other(format!("{other} doesn't have {filename}")))?;
        return Ok((bytes, format!("Director {}", s.director.info.name)));
    }
    Err(AppError::Other("from must be path:<file>, backup:<file> or director:<name>".into()))
}

pub async fn install_driver(app: &Arc<App>, a: InstallDriverArgs, source: &str) -> AppResult<Value> {
    let (bytes, from) = driver_bytes(app, &a.filename, &a.from).await?;
    let op = Op::InstallDriver { filename: a.filename, source: from, bytes };
    let r = approvals::propose(app, a.director.as_deref(), vec![op], a.reason, source).await?;
    Ok(outcome(&r))
}

async fn load_source(app: &Arc<App>, src: &str) -> AppResult<(String, Project, c4::Names)> {
    if let Some(file) = src.strip_prefix("backup:") {
        let path = backups::resolve(app, file)?;
        let (_, p) = backups::read_project(&path)?;
        return Ok((format!("backup {file}"), p, c4::Names::default()));
    }
    let which = src.strip_prefix("live").map(|r| r.trim_start_matches(':')).filter(|r| !r.is_empty());
    let s = app.session(which).await?;
    let snap = s.snapshot(false).await?;
    Ok((format!("live {}", s.director.info.name), snap.project.clone(), s.names().await?))
}

pub async fn compare(app: &Arc<App>, a: CompareArgs) -> AppResult<Value> {
    let (la, pa, na) = load_source(app, &a.from).await?;
    let (lb, pb, nb) = load_source(app, &a.to).await?;
    let mut names = na;
    names.connections.extend(nb.connections);
    names.events.extend(nb.events);
    let d = approvals::redact(diff(&pa, &pb, &names, DiffOptions { runtime: a.runtime }));
    Ok(json!({ "from": la, "to": lb, "diff": d }))
}

pub async fn director_read(app: &Arc<App>, a: ReadArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let params: Vec<(String, Value)> = a.params.into_iter().collect();
    Ok(s.director.read(&a.method, &params).await?)
}

/// What a caller learns about its proposal.
pub fn outcome(a: &Approval) -> Value {
    let created: Vec<u32> = a.applied.iter().flat_map(|x| x.created.iter().copied()).collect();
    let verification = a.verification.as_ref().map(|v| json!({
        "predicted_changes_seen": v.matched,
        "predicted_but_missing": v.missing,
        "other_changes_director_made": v.side_effects.changes.len(),
    }));
    let message = match a.status {
        Status::Applied => "Approved and applied.".to_string(),
        Status::Denied => match &a.note {
            Some(n) => format!("The user declined this change: {n}"),
            None => "The user declined this change. Ask what they want instead.".into(),
        },
        Status::Expired => "No one approved this within 15 minutes; nothing was changed.".into(),
        Status::Failed => format!("Approved, but Director refused: {}", a.error.clone().unwrap_or_default()),
        Status::Pending | Status::Applying => "Still in progress.".into(),
    };
    json!({
        "status": a.status, "message": message, "approval_id": a.id, "changes": a.descriptions,
        "created_item_ids": created, "restore_point": a.restore_point, "verification": verification,
    })
}

pub async fn propose(app: &Arc<App>, a: ProposeArgs, source: &str) -> AppResult<Value> {
    if a.ops.iter().any(|o| matches!(o, Op::LoadProject { .. })) {
        return Err(AppError::Other("use load_backup to replace a whole project".into()));
    }
    if a.ops.iter().any(|o| matches!(o, Op::InstallDriver { .. })) {
        return Err(AppError::Other("use install_driver to put a driver file on a controller".into()));
    }
    let r = approvals::propose(app, a.director.as_deref(), a.ops, a.reason, source).await?;
    Ok(outcome(&r))
}

pub async fn load_backup(app: &Arc<App>, a: LoadBackupArgs, source: &str) -> AppResult<Value> {
    let path = backups::resolve(app, &a.backup)?;
    let (xml, _) = backups::read_project(&path)?;
    let label = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let r = approvals::propose(app, a.director.as_deref(), vec![Op::LoadProject { label, xml }], a.reason, source).await?;
    Ok(outcome(&r))
}

pub async fn controller_drivers(app: &Arc<App>, a: DirectorArg) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let b = app.broker(&s).await?;
    let list = b.list_drivers().await.map_err(|e| AppError::Other(e.to_string()))?;
    Ok(json!({ "drivers": list }))
}

pub fn library_drivers(app: &App) -> Value {
    json!({ "drivers": crate::library::list(app) })
}

pub fn import_driver(app: &App, a: ImportDriverArgs) -> AppResult<Value> {
    let d = crate::library::import(app, std::path::Path::new(&a.path))?;
    Ok(serde_json::to_value(d).unwrap_or_default())
}

/// Add a device for a driver file, installing the file first if the controller lacks it
/// (from the library or another connected Director), optionally identifying it on the
/// network — one approval for all of it.
pub async fn add_driver(app: &Arc<App>, a: AddDriverArgs, source: &str) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let mut ops = Vec::new();
    let mut meta = crate::library::find(app, &a.filename).map(|(_, d)| d.meta);
    let installed = match app.broker(&s).await {
        Ok(b) => b.driver_info(&a.filename).await.map_err(|e| AppError::Other(e.to_string()))?,
        // Without the web API we can't install; Director will say if the file is missing.
        Err(_) => Some(Value::Null),
    };
    if installed.is_none() {
        let (bytes, from) = match crate::library::find(app, &a.filename) {
            Some((bytes, d)) => (bytes, if d.source == "composer" { "Composer's driver folder".to_string() } else { "the driver library".to_string() }),
            None => match from_other_director(app, &s.id, &a.filename).await {
                Some(found) => found,
                None => {
                    let bytes = c4::drivers::download(&app.http, &a.filename).await.map_err(|e| {
                        AppError::Other(format!(
                            "{e}. It isn't on this controller, in the driver library or on another connected \
                             Director either; import the file into the library first."
                        ))
                    })?;
                    let _ = crate::library::store(app, &a.filename, &bytes);
                    (bytes, "Control4's driver database (checksum verified)".to_string())
                }
            },
        };
        if meta.is_none() {
            meta = c4::drivers::LocalDriver::read(&a.filename, &bytes);
        }
        ops.push(Op::InstallDriver { filename: a.filename.clone(), source: from, bytes });
    }
    let name = a
        .name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .or_else(|| meta.as_ref().map(|m| m.name.clone()).filter(|n| !n.is_empty()))
        .unwrap_or_else(|| a.filename.clone());
    ops.push(Op::AddDevice { room: a.room, name, driver: a.filename.clone() });
    if let Some(id) = a.identify {
        let binding = id.binding.or_else(|| meta.as_ref().and_then(|m| m.network_bindings.first().copied())).unwrap_or(6001);
        ops.push(Op::AddNetworkBinding {
            device: 0,
            binding,
            address_type: id.address_type.unwrap_or(1),
            address: id.address,
            search_type: id.search_type,
        });
    }
    let r = approvals::propose(app, Some(&s.id), ops, a.reason, source).await?;
    Ok(outcome(&r))
}

async fn from_other_director(app: &Arc<App>, except: &str, filename: &str) -> Option<(Vec<u8>, String)> {
    for id in app.connected().await.into_iter().filter(|id| id != except) {
        let Ok(s) = app.session(Some(&id)).await else { continue };
        let Ok(b) = app.broker(&s).await else { continue };
        if let Ok(Some(bytes)) = b.download_driver(filename).await {
            let _ = crate::library::store(app, filename, &bytes);
            return Some((bytes, format!("Director {}", s.director.info.name)));
        }
    }
    None
}

pub fn ui_context(app: &App) -> Value {
    let ctx = app.ui.read().unwrap().clone();
    if ctx.is_null() {
        json!({ "note": "the openComposer window hasn't reported what it shows (is it open?)" })
    } else {
        ctx
    }
}

pub fn ui_show(app: &App, a: UiShowArgs) -> AppResult<Value> {
    app.emit("ui-command", &a);
    Ok(json!({ "ok": true, "shown": a }))
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct IconsArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// Driver files to get icons for; omit for every driver in the project.
    #[serde(default)]
    pub filenames: Option<Vec<String>>,
}

/// Driver icons as data URLs. A .c4z carries its own icon, which the controller serves from
/// the package's www folder; .c4i drivers use Composer's stock images (not on the controller),
/// so they get none and the UI shows a generic icon for their proxy type.
pub async fn driver_icons(app: &Arc<App>, a: IconsArgs) -> AppResult<Value> {
    use base64::Engine;
    let s = app.session(a.director.as_deref()).await?;
    let cat = s.catalog(false).await?;
    let snap = s.snapshot(false).await?;
    // driver file → (declared icon path, one item using it)
    let mut wanted: std::collections::BTreeMap<String, (Option<String>, Option<u32>)> = Default::default();
    for it in snap.project.items.values() {
        if let Some(d) = &it.driver {
            let declared = cat.devices.get(&it.id).and_then(|i| i.icon.clone());
            let e = wanted.entry(d.clone()).or_insert((None, None));
            e.0 = e.0.take().or(declared);
            e.1.get_or_insert(it.id);
        }
    }
    if let Some(list) = a.filenames {
        let keep: std::collections::HashSet<String> = list.iter().map(|f| f.to_lowercase()).collect();
        for f in list {
            wanted.entry(f).or_insert((None, None));
        }
        wanted.retain(|k, _| keep.contains(&k.to_lowercase()));
    }
    let host = s.director.info.host.clone();
    let mut cache = s.icons.lock().await;
    let todo: Vec<_> = wanted.into_iter().filter(|(f, _)| !cache.contains_key(f)).collect();
    let mut set = tokio::task::JoinSet::new();
    for (file, (path, _)) in &todo {
        if !file.to_lowercase().ends_with(".c4z") {
            continue;
        }
        let stem = file.rsplit_once('.').map(|(s, _)| s.to_string()).unwrap_or_else(|| file.clone());
        let path = path.clone().unwrap_or_else(|| "icons/device_sm.png".into());
        let (http, host, file) = (app.http.clone(), host.clone(), file.clone());
        set.spawn(async move {
            let url = format!("http://{host}/c4z/{stem}/www/{}", path.trim_start_matches('/'));
            let got = async {
                let r = http.get(&url).timeout(std::time::Duration::from_secs(5)).send().await.ok()?;
                if !r.status().is_success() {
                    return None;
                }
                let mime = r.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("image/png").to_string();
                let bytes = r.bytes().await.ok()?;
                Some(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(&bytes)))
            }
            .await;
            (file, got)
        });
    }
    let mut fetched: HashMap<String, Option<String>> = HashMap::new();
    while let Some(Ok((f, icon))) = set.join_next().await {
        fetched.insert(f, icon);
    }
    // A Virtual Director has no web server for packages; ask its web API per item instead.
    if fetched.values().any(Option::is_none) {
        if let Ok(b) = app.broker(&s).await {
            for (file, (_, item)) in &todo {
                if fetched.get(file).is_some_and(Option::is_none) {
                    if let Some(id) = item {
                        if let Some(icon) = b.item_icon(*id).await {
                            fetched.insert(file.clone(), Some(icon));
                        }
                    }
                }
            }
        }
    }
    for (file, _) in todo {
        cache.insert(file.clone(), fetched.remove(&file).flatten());
    }
    Ok(json!({ "icons": cache.iter().filter_map(|(k, v)| v.as_ref().map(|v| (k.clone(), v.clone()))).collect::<HashMap<_, _>>() }))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CommandArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// Device or proxy to send the command to.
    pub device: u32,
    /// Command name as the driver declares it (get_item → commands), e.g. ON, SET_LEVEL.
    pub command: String,
    #[serde(default)]
    pub params: Vec<c4::ops::CodeParam>,
}

/// Send a command to a device right now (Composer's device control). It acts on real
/// equipment: from the app's own controls it is sent at once; from an assistant it is an
/// approval like any other change. Refused on read-only Directors either way.
pub async fn send_command(app: &Arc<App>, a: CommandArgs, source: &str) -> AppResult<Value> {
    let saved = app.resolve_director(a.director.as_deref())?;
    app.ensure_writable(&saved)?;
    let op = Op::SendCommand { device: a.device, command: a.command, params: a.params };
    if source == crate::commands::UI_SOURCE {
        let s = app.session(Some(&saved.id)).await?;
        let r = op.apply(&s.director, None).await?;
        return Ok(json!({ "status": "sent", "reply": r.notes }));
    }
    let r = approvals::propose(app, Some(&saved.id), vec![op], None, source).await?;
    Ok(outcome(&r))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StateArgs {
    #[serde(default)]
    pub director: Option<String>,
    pub device: u32,
}

/// A device's variables as they are right now (power, level, input…), for control panels.
pub async fn device_state(app: &Arc<App>, a: StateArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let v = s.director.read("GetVariablesByDevice", &[("iddevice".into(), json!(a.device))]).await?;
    Ok(json!({ "device": a.device, "variables": v }))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeviceReadArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// Device, room or proxy to read from.
    pub device: u32,
    /// A read-only device command — `GET_*` or `IS_*`. e.g. `GET_AUDIO_MEDIA` to browse what
    /// a room can play (the media list Composer shows), `GET_VOLUME_LEVEL`, `IS_MUTED`. A
    /// command that changes something is refused here; send those through `send_command`.
    pub command: String,
    /// Command params as `{name, type, value}`, e.g. a browse cursor for `GET_AUDIO_MEDIA`.
    #[serde(default)]
    pub params: Vec<c4::ops::CodeParam>,
}

/// Read a device/room/proxy with a `GET_*`/`IS_*` command and return its reply — how Composer
/// browses audio media or reads a device's live settings. No approval: it only reads. This is
/// how an MCP client browses media (`GET_AUDIO_MEDIA`) to play a station into a room without
/// the Composer UI.
pub async fn device_read(app: &Arc<App>, a: DeviceReadArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let params: Vec<(&str, &str, &str)> =
        a.params.iter().map(|p| (p.name.as_str(), p.r#type.as_str(), p.value.as_str())).collect();
    let reply = s.director.device_read(a.device, &a.command, &params).await?;
    Ok(json!({ "device": a.device, "command": a.command, "reply": reply }))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MediaArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// Room id (from project_overview / network paths), e.g. the GARAGE room.
    pub room: u32,
}

/// What a room can play — its Watch/Listen source lists from the controller's REST API, the
/// same list Control4's navigator and real Composer show. Audio sources (TuneIn, etc.) are
/// under `listen_devices`. Read-only.
pub async fn media_sources(app: &Arc<App>, a: MediaArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let b = app.broker(&s).await?;
    let media = b.room_media(a.room).await.map_err(|e| AppError::Other(e.to_string()))?;
    Ok(json!({ "room": a.room, "media": media }))
}

/// Saved favorites from the controller (a user's pinned stations/menus — e.g. TuneIn favorites).
/// Each has a `path` that is a menu or a `/rooms/:r/items/:i` pin. Read-only.
pub async fn favorites(app: &Arc<App>, a: DirectorArg) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let b = app.broker(&s).await?;
    let favs = b.favorites().await.map_err(|e| AppError::Other(e.to_string()))?;
    Ok(json!({ "favorites": favs }))
}

/// A room's live state over the REST API — now-playing and the selected source (the variable
/// bus `GET /api/v1/items/:id/variables`). Pass the room id. Read-only.
pub async fn now_playing(app: &Arc<App>, a: MediaArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let b = app.broker(&s).await?;
    let vars = b.item_variables(a.room).await.map_err(|e| AppError::Other(e.to_string()))?;
    Ok(json!({ "room": a.room, "variables": vars }))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TabsArgs {
    #[serde(default)]
    pub director: Option<String>,
    pub device: u32,
}

/// What Composer's own editor for a built-in agent shows (Scheduler events, Advanced
/// Lighting scenes, announcements, wake/sleep rooms, notification templates), read live
/// from the agent. `view` is null for agents Composer shows with the generic tabs only.
pub async fn agent_view(app: &Arc<App>, a: ItemArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let (snap, cat) = (s.snapshot(false).await?, s.catalog(false).await?);
    crate::agent_views::view(&s.director, &snap.project, &cat, a.id).await
}

/// The web tabs a device's driver declares, as URLs to open in the app (see `webui`).
pub async fn driver_tabs(app: &Arc<App>, a: TabsArgs) -> AppResult<Value> {
    crate::webui::tabs(app, a.director.as_deref(), a.device).await
}
