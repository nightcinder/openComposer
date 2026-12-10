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

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct RegistryDriverArgs {
    /// The open-registry driver id, from a search result's `id` (e.g. AirGradient_LocalAPI).
    pub id: String,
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
    /// `backup:<file in the library>`, `director:<another Director>`, or `online`
    /// (Control4's driver database, checked against its md5).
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
    let (snap, mut cat) = (s.snapshot(false).await?, s.catalog(false).await?);
    // Connections its driver adds at runtime aren't in the catalog; Director lists them.
    if let Ok(live) = s.director.live_connections(a.id).await {
        if live.iter().any(|c| !cat.devices.get(&a.id).is_some_and(|d| d.connections.iter().any(|k| k.id == c.id))) {
            let mut merged = (*cat).clone();
            merged.add_runtime_connections(a.id, live);
            cat = Arc::new(merged);
        }
    }
    // DYNAMIC_LIST choices ("Driver Actions" and the like) aren't in the catalog; when a property
    // declares one with no static items, ask the driver to publish them, as Composer does.
    let runtime_lists = if cat
        .devices
        .get(&a.id)
        .is_some_and(|d| d.properties.iter().any(|p| p.prop_type.eq_ignore_ascii_case("DYNAMIC_LIST") && p.items.is_empty()))
    {
        s.director.property_lists(a.id).await
    } else {
        Default::default()
    };
    // Its driver's own variables aren't in the project file either; Director lists them.
    let mut p = snap.project.clone();
    if let Ok(live) = s.director.live_variables(a.id).await {
        p.add_runtime_variables(live);
    }
    views::item(&p, &cat, a.id, &runtime_lists).ok_or_else(|| AppError::Other(format!("no item #{} in this project", a.id)))
}

pub async fn connections(app: &Arc<App>, a: ConnectionsArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let (snap, cat) = (s.snapshot(false).await?, s.catalog(false).await?);
    Ok(views::connections(&snap.project, &cat, a.device, a.class.as_deref(), a.unconnected_only))
}

pub async fn programming(app: &Arc<App>, a: ProgrammingArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let (snap, cat) = (s.snapshot(false).await?, s.catalog(false).await?);
    // Lines can test or set a driver's own variables, which the project file doesn't list;
    // read the live variables of the devices the shown lines name, so the lines name them.
    let shown: Vec<c4::model::CodeItem> = snap
        .project
        .programming
        .iter()
        .filter(|(k, _)| a.device.is_none_or(|d| k.split(':').next() == Some(d.to_string().as_str())))
        .flat_map(|(_, lines)| lines.iter().cloned())
        .collect();
    let mut p = snap.project.clone();
    for d in c4::program::variable_devices_in(&shown) {
        if let Ok(live) = s.director.live_variables(d).await {
            p.add_runtime_variables(live);
        }
    }
    Ok(views::programming(&p, &cat, a.device))
}

pub async fn variables(app: &Arc<App>, a: VariablesArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let snap = s.snapshot(false).await?;
    // A device's own variables (the ones its driver creates while running) aren't in the
    // project file; read them live when one device is asked for.
    let Some(device) = a.device else { return Ok(views::variables(&snap.project, None, a.hidden)) };
    let mut p = snap.project.clone();
    p.add_runtime_variables(s.director.live_variables(device).await?);
    Ok(views::variables(&p, Some(device), a.hidden))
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
    // Control4's own database and the open registry are queried together; a result's `source` and
    // `install_from` say which it is and how to install it. The open registry has no SDDP search
    // type, so a search_type query is Control4-only.
    let c4 = c4::drivers::search(&app.http, &a.text, a.search_type.as_deref(), rows).await;
    let reg = if a.search_type.is_some() {
        Ok(c4::registry::RegistrySearch::default())
    } else {
        c4::registry::search(&app.http, &a.text, rows).await
    };

    let mut merged: Vec<Value> = Vec::new();
    let mut sources = serde_json::Map::new();
    match &c4 {
        Ok(r) => {
            for d in &r.drivers {
                let mut v = serde_json::to_value(d).unwrap_or_default();
                if let Value::Object(m) = &mut v {
                    m.insert("source".into(), json!("control4"));
                    m.insert("install_from".into(), json!("online"));
                }
                merged.push(v);
            }
            sources.insert("control4".into(), json!({ "total": r.total, "shown": r.drivers.len() }));
        }
        Err(e) => {
            sources.insert("control4".into(), json!({ "error": format!("driver database unreachable: {e}") }));
        }
    }
    match &reg {
        Ok(r) => {
            for d in &r.drivers {
                let mut v = serde_json::to_value(d).unwrap_or_default();
                if let Value::Object(m) = &mut v {
                    m.insert("source".into(), json!("openc4drivers"));
                    m.insert("install_from".into(), json!(format!("registry:{}", d.id)));
                    if let Some(u) = d.repo_url() {
                        m.insert("repo_url".into(), json!(u));
                    }
                }
                merged.push(v);
            }
            sources.insert("openc4drivers".into(), json!({ "total": r.total, "shown": r.drivers.len() }));
        }
        Err(e) => {
            sources.insert("openc4drivers".into(), json!({ "error": e.to_string() }));
        }
    }
    // If neither source answered, surface that as an error rather than an empty list.
    if c4.is_err() && reg.is_err() {
        return Err(AppError::Other(format!(
            "no driver source reachable: Control4 ({}), registry ({})",
            c4.err().map(|e| e.to_string()).unwrap_or_default(),
            reg.err().map(|e| e.to_string()).unwrap_or_default(),
        )));
    }
    Ok(json!({ "sources": sources, "drivers": merged }))
}

/// One open-registry driver's full record: version history, what it works with, bundled docs and
/// the GitHub repository it comes from. Read-only.
pub async fn registry_driver(app: &Arc<App>, a: RegistryDriverArgs) -> AppResult<Value> {
    let det = c4::registry::detail(&app.http, &a.id).await.map_err(|e| AppError::Other(e.to_string()))?;
    let mut v = serde_json::to_value(&det).unwrap_or_default();
    if let Value::Object(m) = &mut v {
        if let Some(u) = det.repo_url() {
            m.insert("repo_url".into(), json!(u));
        }
        m.insert("install_from".into(), json!(format!("registry:{}", det.id)));
    }
    Ok(v)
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
    if from == "online" {
        return online_driver(app, filename).await;
    }
    if let Some(spec) = from.strip_prefix("registry:") {
        return registry_driver_bytes(app, filename, spec).await;
    }
    Err(AppError::Other(
        "from must be path:<file>, backup:<file>, director:<name>, online or registry:<id>".into(),
    ))
}

/// A driver file from the open registry (`registry:<id>`, or `registry:<id>@<tag>` for a specific
/// release). The download is checked against the version's sha256 and kept in the library under the
/// name it is being installed as.
async fn registry_driver_bytes(app: &Arc<App>, filename: &str, spec: &str) -> AppResult<(Vec<u8>, String)> {
    let (id, tag) = match spec.split_once('@') {
        Some((id, tag)) => (id, Some(tag)),
        None => (spec, None),
    };
    let (bytes, ver) = c4::registry::download(&app.http, id, tag).await.map_err(|e| AppError::Other(e.to_string()))?;
    let _ = crate::library::store(app, filename, &bytes);
    Ok((bytes, format!("the open registry ({id} {}, checksum verified)", ver.tag)))
}

/// A driver file from Control4's driver database, as Composer downloads one it doesn't have.
/// `c4::drivers::download` checks it against the database's md5; the library keeps a copy so a
/// later install doesn't download it again.
async fn online_driver(app: &Arc<App>, filename: &str) -> AppResult<(Vec<u8>, String)> {
    let bytes = c4::drivers::download(&app.http, filename).await.map_err(|e| AppError::Other(e.to_string()))?;
    let _ = crate::library::store(app, filename, &bytes);
    Ok((bytes, "Control4's driver database (checksum verified)".to_string()))
}

pub async fn install_driver(app: &Arc<App>, a: InstallDriverArgs, source: &str) -> AppResult<Value> {
    let (bytes, from) = driver_bytes(app, &a.filename, &a.from).await?;
    let op = Op::InstallDriver { filename: a.filename, source: from, bytes };
    let r = approvals::propose(app, a.director.as_deref(), vec![op], a.reason, source).await?;
    Ok(outcome(&r))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateDriverArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// Driver file name already on the controller, e.g. daylight_lighting_scheduler.c4z
    pub filename: String,
    /// Where to take the new file from: `path:<absolute path on this computer>`,
    /// `backup:<file in the library>`, `director:<another Director>`, or `online`
    /// (Control4's driver database, checked against its md5).
    pub from: String,
    /// Update even when the versions are equal or the new one is older. Default false.
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub reason: Option<String>,
    /// Seconds to wait, through any Director restart, until every device running the file
    /// (and the `also` files) reports the new version, up to 1800. 0 (default) returns after a few seconds.
    #[serde(default)]
    pub wait_secs: u64,
    /// Other driver files this update also moves to the same version — a driver that updates
    /// its own child drivers, say. Their devices are waited for too.
    #[serde(default)]
    pub also: Vec<String>,
}

/// Replace a driver that devices already run, as Composer's "Update Driver" does: ask the
/// controller's Driver Update agent first (no change), refuse on its say-so, then upload the
/// file and tell the agent to apply it, as one approved change with a restore point.
pub async fn update_driver(app: &Arc<App>, a: UpdateDriverArgs, source: &str) -> AppResult<Value> {
    let (bytes, from) = driver_bytes(app, &a.filename, &a.from).await?;
    let new_xml = c4::driver_update::driver_xml(&bytes)
        .ok_or_else(|| AppError::Other(format!("{} has no driver.xml inside; update_driver needs a .c4z package", a.filename)))?;
    let s = app.session(a.director.as_deref()).await?;
    app.ensure_writable(&app.resolve_director(a.director.as_deref())?)?;
    let agent = c4::driver_update::find_agent(&s.snapshot(false).await?.project).ok_or_else(|| {
        AppError::Other(format!(
            "this project has no Driver Update agent ({}), so devices can't be moved to the new file in place",
            c4::driver_update::AGENT_DRIVER
        ))
    })?;
    let ev = s.director.evaluate_driver(agent, &a.filename, &new_xml).await?;
    if !ev.can_update_driver {
        return Ok(json!({ "status": "refused", "message": format!("The Driver Update agent says {} can't be updated ({}).", a.filename, ev.update_code), "evaluation": ev }));
    }
    if ev.prompt_overwrite && !a.force {
        return Ok(json!({
            "status": "not_updated",
            "message": format!("{} Nothing was changed; pass force=true to update anyway.", ev.prompt_overwrite_message),
            "evaluation": ev,
        }));
    }
    // A forced update replaces an equal or newer version: say so on the card being approved.
    let reason = match (ev.prompt_overwrite, a.reason) {
        (true, r) => Some(format!("Forced: {}{}", ev.prompt_overwrite_message.trim(), r.map(|r| format!(" — {r}")).unwrap_or_default())),
        (false, r) => r,
    };
    let op = Op::UpdateDriver { filename: a.filename.clone(), source: from, agent, restart: ev.requires_restart, bytes };
    let r = approvals::propose(app, a.director.as_deref(), vec![op], reason, source).await?;
    let mut out = outcome(&r);
    out["evaluation"] = json!(ev);
    if r.status == Status::Applied && a.wait_secs > 0 {
        let version = new_xml
            .split_once("<version>")
            .and_then(|(_, rest)| rest.split_once("</version>"))
            .map(|(v, _)| v.trim().to_string())
            .unwrap_or_default();
        let mut files = vec![a.filename.clone()];
        files.extend(a.also.iter().cloned());
        let wait = a.wait_secs.min(1800);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(wait);
        let (mut last, mut done, mut unreachable) = (json!(null), false, false);
        while !done && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_secs(5)).await;
            // A Director restart closes the connection; a new session reconnects once it is back.
            match instances(app, a.director.as_deref(), &files, &[]).await {
                Ok(rows) => {
                    done = !version.is_empty()
                        && rows.as_array().is_some_and(|r| r.iter().all(|d| d["version"].as_str() == Some(version.as_str())));
                    last = rows;
                }
                Err(_) => unreachable = true,
            }
        }
        out["devices"] = last;
        out["all_updated"] = json!(done);
        out["director_unreachable_during_wait"] = json!(unreachable);
        if !done {
            out["note"] = json!(format!("Not every device reported version {version} within {wait} s; call driver_instances to check again."));
        }
        return Ok(out);
    }
    if r.status == Status::Applied {
        // The agent applies it asynchronously; give it a moment, then read what the controller has.
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        let installed = match app.broker(&s).await {
            Ok(b) => b.driver_info(&a.filename).await.ok().flatten(),
            Err(_) => None,
        };
        out["installed"] = json!(installed);
        out["note"] = json!("The update runs on the controller after the request; if installed.version hasn't changed yet, call driver_status again in a few seconds.");
    }
    Ok(out)
}

/// Each device running one of `files` (all devices with a driver when empty): its name, room,
/// driver file, the version Director reports, and the named properties' values. Reads fresh.
async fn instances(app: &Arc<App>, director: Option<&str>, files: &[String], properties: &[String]) -> AppResult<Value> {
    let s = app.session(director).await?;
    let (snap, cat) = (s.snapshot(true).await?, s.catalog(true).await?);
    Ok(views::instances(&snap.project, &cat, files, properties))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InstancesArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// Driver files, e.g. ["my_driver.c4z"]. Empty lists every device that runs a driver.
    #[serde(default)]
    pub filenames: Vec<String>,
    /// Property names to include for each device, e.g. ["Driver Status"].
    #[serde(default)]
    pub properties: Vec<String>,
}

pub async fn driver_instances(app: &Arc<App>, a: InstancesArgs) -> AppResult<Value> {
    let rows = instances(app, a.director.as_deref(), &a.filenames, &a.properties).await?;
    Ok(json!({ "devices": rows }))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UiRequestArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// The driver's device id.
    pub device: u32,
    /// The command its UI page sends, e.g. a setup page's request command.
    pub command: String,
    /// Params as `{name, type, value}`, exactly as the page sends them.
    #[serde(default)]
    pub params: Vec<c4::ops::CodeParam>,
    /// The command the driver answers with; the call returns once it arrives.
    #[serde(default)]
    pub reply: Option<String>,
    /// Only a reply with a param containing this text counts (a request id, say).
    #[serde(default)]
    pub until: Option<String>,
    /// Seconds to wait for the reply. Default 30, at most 300.
    #[serde(default)]
    pub wait_secs: Option<u64>,
    /// The page's request as a JSON object, for pages that send their arguments as base64 JSON
    /// in one param (`data_param`). A `request` id is added when it has none, and the call
    /// waits for, and returns as `reply`, the answer that carries it.
    #[serde(default)]
    pub data: Option<serde_json::Map<String, Value>>,
    /// The param `data` is sent in. Default `DATA`.
    #[serde(default)]
    pub data_param: Option<String>,
}

/// `data` as the page sends it: `(the param, its request id)`.
fn page_data(mut data: serde_json::Map<String, Value>, param: Option<String>) -> (c4::ops::CodeParam, String) {
    use base64::Engine;
    let request = match data.get("request").and_then(Value::as_str) {
        Some(id) => id.to_string(),
        None => {
            let id = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
            data.insert("request".into(), json!(id));
            id
        }
    };
    let value = base64::engine::general_purpose::STANDARD.encode(Value::Object(data).to_string());
    (c4::ops::CodeParam { name: param.unwrap_or_else(|| "DATA".into()), r#type: "STRING".into(), value }, request)
}

/// Drive a driver's own UI the way its page does: send the command, return what the driver
/// pushed back (replies and progress). Like `send_command`, it runs at once: a page's command
/// operates the driver, and a read-only Director refuses it.
pub async fn ui_request(app: &Arc<App>, mut a: UiRequestArgs) -> AppResult<Value> {
    let request = a.data.take().map(|data| {
        let (param, id) = page_data(data, a.data_param.take());
        a.params.push(param);
        id
    });
    if a.until.is_none() {
        a.until = request.clone();
    }
    let saved = app.resolve_director(a.director.as_deref())?;
    app.ensure_writable(&saved)?;
    let s = app.session(Some(&saved.id)).await?;
    let wait = Duration::from_secs(a.wait_secs.unwrap_or(30).min(300));
    // Marked before sending, so a reply that arrives while the command is sent still counts.
    let mark = s.director.ui.mark();
    let op = Op::SendCommand { device: a.device, command: a.command.clone(), params: a.params };
    op.apply(&s.director, None).await?;
    let (messages, answered) =
        s.director.ui_replies(a.device, mark, a.reply.as_deref(), a.until.as_deref(), wait).await;
    // A JSON param is returned parsed, so the caller reads the driver's answer directly.
    let messages: Vec<Value> = messages
        .into_iter()
        .map(|m| {
            let params: serde_json::Map<String, Value> = m
                .params
                .into_iter()
                .map(|(k, v)| {
                    let parsed = serde_json::from_str::<Value>(&v).ok().filter(|p| p.is_object() || p.is_array());
                    (k, parsed.unwrap_or(Value::String(v)))
                })
                .collect();
            json!({ "seq": m.seq, "command": m.command, "params": params })
        })
        .collect();
    let mut out = json!({ "status": "sent", "device": a.device, "command": a.command, "answered": answered });
    // The answer to a `data` request: the reply's JSON object that carries its id.
    if let (Some(id), Some(reply)) = (&request, &a.reply) {
        let answer = messages
            .iter()
            .filter(|m| m["command"] == json!(reply))
            .flat_map(|m| m["params"].as_object().into_iter().flat_map(|p| p.values()))
            .find(|v| v["request"] == json!(id));
        out["reply"] = answer.cloned().unwrap_or(Value::Null);
    }
    out["messages"] = json!(messages);
    Ok(out)
}

#[cfg(test)]
mod page_data_tests {
    use super::*;

    #[test]
    fn sends_the_page_json_as_base64_with_a_request_id() {
        use base64::Engine;
        let data = json!({"setup": "fan"}).as_object().unwrap().clone();
        let (param, id) = page_data(data, None);
        assert_eq!((param.name.as_str(), id.len()), ("DATA", 16));
        let sent: Value = serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(param.value).unwrap()).unwrap();
        assert_eq!(sent, json!({"setup": "fan", "request": id}));
        let given = json!({"request": "r1"}).as_object().unwrap().clone();
        assert_eq!(page_data(given, Some("ARGS".into())).1, "r1");
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PropertyFromFileArgs {
    #[serde(default)]
    pub director: Option<String>,
    pub device: u32,
    /// The property's name, as in get_item.
    pub name: String,
    /// An absolute path to a file only you can read (mode 0600 or tighter), at most 64 KiB.
    pub path: String,
    /// Take this top-level string field of the file's JSON instead of the whole file.
    #[serde(default)]
    pub json_key: Option<String>,
}

/// A secret (a token, a password) read from a private file, so it is never typed into a
/// tool call or shown in a reply.
fn read_private_value(path: &str, json_key: Option<&str>) -> AppResult<String> {
    use std::io::Read;
    let bad = |why: &str| AppError::Other(format!("{path}: {why}"));
    if !std::path::Path::new(path).is_absolute() {
        return Err(bad("give an absolute path"));
    }
    let file = open_private(path).map_err(|e| bad(&e))?;
    let mut text = String::new();
    file.take(64 * 1024 + 1).read_to_string(&mut text).map_err(|e| bad(&e.to_string()))?;
    if text.len() > 64 * 1024 {
        return Err(bad("is larger than 64 KiB"));
    }
    let value = match json_key {
        Some(k) => serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get(k).and_then(Value::as_str).map(String::from))
            .ok_or_else(|| bad(&format!("has no string field “{k}”")))?,
        None => text.trim_end_matches(['\r', '\n']).to_string(),
    };
    if value.is_empty() {
        return Err(bad("is empty"));
    }
    Ok(value)
}

/// The file itself (not where a link points), when it is a regular file only you can read.
#[cfg(unix)]
fn open_private(path: &str) -> Result<std::fs::File, String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    // SAFETY: getuid has no preconditions and cannot fail.
    if !meta.is_file() || meta.uid() != unsafe { libc::getuid() } || meta.mode() & 0o077 != 0 {
        return Err("must be a regular file you own that no one else can read (chmod 600)".into());
    }
    Ok(file)
}

// ponytail: Windows has no mode bits, so only "a regular file, not a link" is checked, not who
// else may read it. Upgrade path: check that the file's DACL grants access to the current user only.
#[cfg(not(unix))]
fn open_private(path: &str) -> Result<std::fs::File, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("must be a regular file".into());
    }
    std::fs::File::open(path).map_err(|e| e.to_string())
}

/// Set a property to a value read from a private file. The value never appears in the result.
pub async fn set_property_from_file(app: &Arc<App>, a: PropertyFromFileArgs, source: &str) -> AppResult<Value> {
    let value = read_private_value(&a.path, a.json_key.as_deref())?;
    let op = Op::SetProperty { device: a.device, name: a.name.clone(), value: value.clone() };
    let why = format!("Set “{}” from {}", a.name, a.path);
    let r = approvals::propose(app, a.director.as_deref(), vec![op], Some(why), source).await?;
    let shown = outcome(&r).to_string().replace(&value, c4::model::REDACTED);
    Ok(serde_json::from_str(&shown).unwrap_or(Value::Null))
}

#[cfg(all(test, unix))]
mod private_value_tests {
    use super::*;

    #[test]
    fn reads_a_secret_only_from_a_private_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("oc-secret-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("token.json");
        std::fs::write(&path, r#"{"token":"abc"}"#).unwrap();
        let p = path.to_str().unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_private_value(p, Some("token")).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_private_value(p, Some("token")).unwrap(), "abc");
        assert!(read_private_value(p, Some("missing")).is_err());
        assert!(read_private_value("token.json", None).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KeypadButtonsArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// The keypad's proxy (get_item on the keypad → children; its driver is keypad_proxy.c4i).
    pub keypad: u32,
}

/// A keypad's buttons as its proxy reports them (Composer's Assembled Keypad), top first, each
/// with the connection other drivers' button links are wired to.
pub async fn keypad_buttons(app: &Arc<App>, a: KeypadButtonsArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let reply = s.director.agent_read(a.keypad, "GET_PROPERTIES", &[]).await?;
    let buttons = c4::keypad::parse_buttons(&reply).ok_or_else(|| {
        AppError::Other(format!("#{} reports no keypad buttons; give the keypad's proxy (get_item on the keypad → children)", a.keypad))
    })?;
    // Each button's connection is named after it; match by name rather than by a numbering rule.
    let links = s.director.live_connections(a.keypad).await.unwrap_or_default();
    let link = |name: &str| {
        let want = format!("{name} Button Link");
        links.iter().find(|c| c.name == want && c.classes.iter().any(|k| k == "BUTTON_LINK")).map(|c| c.id)
    };
    let out: Vec<Value> = buttons
        .iter()
        .map(|b| {
            json!({
                "button": b.id,
                "name": b.name,
                "slots": b.slots,
                "led_behavior": c4::keypad::LedBehavior::name_of(b.led_behavior),
                "on_color": b.on_color,
                "off_color": b.off_color,
                "current_color": b.current_color,
                "engraving": b.engraving,
                "connection": link(&b.name),
            })
        })
        .collect();
    Ok(json!({
        "keypad": a.keypad,
        "buttons": out,
        "hint": "Change buttons with propose_changes op keypad_button {keypad, change: {action: add | set | remove, button, ...}}; \
            wire one with add_connection on its connection (class BUTTON_LINK); press one with send_command \
            KEYPAD_BUTTON_ACTION {BUTTON_ID, ACTION: 0 release, 1 push, 2 click}. current_color is what the keypad \
            last confirmed, so it doesn't change on a keypad with no hardware.",
    }))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LuaOutputArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// The driver's device id (as in project_overview).
    pub iddevice: u32,
    /// How long to wait for new lines before answering (default 0: answer at once; at most 60).
    #[serde(default)]
    pub seconds: Option<u64>,
    /// Only lines containing this text (any case).
    #[serde(default)]
    pub contains: Option<String>,
}

/// What a driver printed (the Lua tab in Composer): lines buffered since openComposer connected
/// to this Director (up to 500 per device) plus any that arrive during the wait.
pub async fn lua_output(app: &Arc<App>, a: LuaOutputArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    // Waiting is opt-in: a long default blocks the UI and outlasts some MCP clients' timeouts.
    let secs = a.seconds.unwrap_or(0).min(60);
    let lines = s.director.lua_output(a.iddevice, std::time::Duration::from_secs(secs), a.contains.as_deref()).await;
    let new = lines.iter().filter(|(_, n)| *n).count();
    let out: Vec<Value> = lines.iter().map(|(l, n)| json!({ "time": l.time, "text": l.text, "new": n })).collect();
    let mut r = json!({ "iddevice": a.iddevice, "waited_seconds": secs, "new_lines": new, "lines": out });
    if out.is_empty() {
        // The usual reason: most drivers only print with their debug property on.
        r["hint"] = json!("Nothing printed since openComposer connected. Most drivers only print with their Debug Mode \
            (or Debug Level) property turned on; set it, make the driver do something, then ask again.");
    }
    Ok(r)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WatchVariablesArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// Devices whose variables to report (device, proxy or room ids). Empty reports every
    /// device's changes, without names.
    #[serde(default)]
    pub devices: Vec<u32>,
    /// How long to wait for new changes before answering (default 0: answer at once; at most 60).
    #[serde(default)]
    pub seconds: Option<u64>,
    /// Only variables whose name contains this text (any case). Needs `devices`.
    #[serde(default)]
    pub variable: Option<String>,
    /// Only changes newer than this `seq` (from an earlier answer's `last_seq`), so a caller can
    /// mark a point, act, and read just what followed.
    #[serde(default)]
    pub after: Option<u64>,
}

/// Names of a device's variables by id, from Director's current list.
async fn variable_names(s: &crate::state::Session, device: u32) -> std::collections::BTreeMap<u32, String> {
    let Ok(v) = s.director.read("GetVariablesByDevice", &[("iddevice".into(), json!(device))]).await else {
        return Default::default();
    };
    let list = &v["variables"]["variable"];
    let items: Vec<&Value> = match list {
        Value::Array(a) => a.iter().collect(),
        Value::Object(_) => vec![list],
        _ => Vec::new(),
    };
    items
        .into_iter()
        .filter_map(|i| Some((i["@variableid"].as_str()?.parse().ok()?, i["@name"].as_str()?.to_string())))
        .collect()
}

/// Variable changes in the order Director reported them: what is buffered since openComposer
/// connected (up to 500 per device) plus what arrives during the wait. Answers "what did this
/// command change, and in what order", which a current-value read can't.
pub async fn watch_variables(app: &Arc<App>, a: WatchVariablesArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    if a.variable.is_some() && a.devices.is_empty() {
        return Err(AppError::Other("`variable` filters by name, which needs `devices`: name the devices to watch.".into()));
    }
    let secs = a.seconds.unwrap_or(0).min(60);
    let (changes, last_seq) = s.director.variable_changes(&a.devices, std::time::Duration::from_secs(secs)).await;
    let after = a.after.unwrap_or(0);
    let mut names = std::collections::BTreeMap::new();
    for d in &a.devices {
        names.insert(*d, variable_names(&s, *d).await);
    }
    let want = a.variable.as_deref().map(str::to_lowercase);
    let out: Vec<Value> = changes
        .into_iter()
        .filter(|(c, _)| c.seq > after)
        .filter_map(|(c, new)| {
            let name = names.get(&c.device).and_then(|n| n.get(&c.variable)).cloned();
            if let Some(w) = &want {
                if !name.as_deref().is_some_and(|n| n.to_lowercase().contains(w.as_str())) {
                    return None;
                }
            }
            Some(json!({ "seq": c.seq, "device": c.device, "variable": c.variable, "name": name, "value": c.value, "new": new }))
        })
        .collect();
    let new = out.iter().filter(|c| c["new"] == json!(true)).count();
    let mut r = json!({ "waited_seconds": secs, "new_changes": new, "last_seq": last_seq, "changes": out });
    if r["changes"].as_array().is_some_and(Vec::is_empty) {
        r["hint"] = json!("No variable changes for these devices since openComposer connected (or since `after`). \
            Make the device do something, then ask again with `seconds` to wait for it.");
    }
    Ok(r)
}

async fn load_source(app: &Arc<App>, src: &str) -> AppResult<(String, Project, c4::agents::AgentState, c4::Names)> {
    if let Some(file) = src.strip_prefix("backup:") {
        let path = backups::resolve(app, file)?;
        let (xml, p) = backups::read_project(&path)?;
        return Ok((format!("backup {file}"), p, c4::agents::AgentState::parse(&xml), c4::Names::default()));
    }
    let which = src.strip_prefix("live").map(|r| r.trim_start_matches(':')).filter(|r| !r.is_empty());
    let s = app.session(which).await?;
    let snap = s.snapshot(false).await?;
    Ok((format!("live {}", s.director.info.name), snap.project.clone(), snap.agents.clone(), s.names().await?))
}

pub async fn compare(app: &Arc<App>, a: CompareArgs) -> AppResult<Value> {
    let (la, pa, aga, na) = load_source(app, &a.from).await?;
    let (lb, pb, agb, nb) = load_source(app, &a.to).await?;
    let mut names = na;
    names.connections.extend(nb.connections);
    names.events.extend(nb.events);
    let d = approvals::redact(diff(&pa, &pb, &aga, &agb, &names, DiffOptions { runtime: a.runtime }));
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
        Status::Pending => "Pending approval. Approvals require the openComposer window; in headless mode nothing can approve it, and it expires after 15 minutes.".into(),
        Status::Applying => "Still in progress.".into(),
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
    if a.ops.iter().any(|o| matches!(o, Op::UpdateDriver { .. })) {
        return Err(AppError::Other("use update_driver to replace a driver devices already use".into()));
    }
    if a.ops.iter().any(|o| matches!(o, Op::InstallDriver { .. })) {
        return Err(AppError::Other("use install_driver to put a driver file on a controller".into()));
    }
    if a.ops.iter().any(|o| matches!(o, Op::StartOsUpdate { .. })) {
        return Err(AppError::Other("use start_os_update to update controllers and touch screens".into()));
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

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UndoArgs {
    /// The applied change to undo (`approval_id` from its result).
    pub approval_id: String,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Propose the undo of an applied change; approved like any change.
pub async fn undo_change(app: &Arc<App>, a: UndoArgs, source: &str) -> AppResult<Value> {
    let r = approvals::undo(app, &a.approval_id, a.reason, source).await?;
    Ok(outcome(&r))
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ExportScenesArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// Scene names to export; all when empty.
    #[serde(default)]
    pub scenes: Vec<String>,
    /// Write the file here as well as returning it (the app's Save dialog).
    #[serde(default)]
    #[schemars(skip)]
    pub path: Option<String>,
}

/// Advanced Lighting scenes as a file another project can import.
pub async fn export_scenes(app: &Arc<App>, a: ExportScenesArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let snap = s.snapshot(false).await?;
    let agent = c4::scenes::lighting_agent(&snap.project).ok_or_else(|| AppError::Other("this project has no Advanced Lighting agent".into()))?;
    let file = c4::scenes::export(&snap.project, &snap.agents, agent, &a.scenes).map_err(AppError::Other)?;
    if let Some(path) = &a.path {
        let json = serde_json::to_vec_pretty(&file).map_err(|e| AppError::Other(e.to_string()))?;
        std::fs::write(path, json).map_err(|e| AppError::Other(format!("couldn't write {path}: {e}")))?;
    }
    Ok(json!({ "file": file, "path": a.path, "scenes": file.scenes.len() }))
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ImportScenesArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// The scenes file, as export_scenes returns it.
    #[serde(default)]
    pub file: Option<c4::scenes::SceneFile>,
    /// Or a scenes file on disk (the app's Open dialog).
    #[serde(default)]
    #[schemars(skip)]
    pub path: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Bring scenes from a file into this project, as one approval: new scenes are added, ones
/// that exist by name get the file's lights. Lights are matched by room and name.
pub async fn import_scenes(app: &Arc<App>, a: ImportScenesArgs, source: &str) -> AppResult<Value> {
    let file = match (a.file, &a.path) {
        (Some(f), _) => f,
        (None, Some(path)) => {
            let bytes = std::fs::read(path).map_err(|e| AppError::Other(format!("couldn't read {path}: {e}")))?;
            serde_json::from_slice(&bytes).map_err(|e| AppError::Other(format!("{path} isn't a scenes file: {e}")))?
        }
        (None, None) => return Err(AppError::Other("give the scenes file (or its path)".into())),
    };
    let s = app.session(a.director.as_deref()).await?;
    let snap = s.snapshot(true).await?;
    let agent = c4::scenes::lighting_agent(&snap.project).ok_or_else(|| AppError::Other("this project has no Advanced Lighting agent".into()))?;
    let plan = c4::scenes::import(&file, &snap.project, &snap.agents, agent).map_err(AppError::Other)?;
    if plan.ops.is_empty() {
        return Err(AppError::Other(match plan.unmatched.is_empty() {
            true => "the file has no scenes".into(),
            false => format!("none of the file's lights are in this project: {}", plan.unmatched.join("; ")),
        }));
    }
    let mut why = format!("Import {} from {}", plural(file.scenes.len(), "lighting scene"), if file.project.is_empty() { "a file" } else { &file.project });
    if !plan.unmatched.is_empty() {
        why.push_str(&format!(". Not found here: {}", plan.unmatched.join("; ")));
    }
    if let Some(r) = a.reason {
        why = format!("{why}. {r}");
    }
    let r = approvals::propose_reviewed(app, a.director.as_deref(), plan.ops.clone(), Some(why), source).await?;
    let mut out = outcome(&r);
    out["added"] = json!(plan.added);
    out["updated"] = json!(plan.updated);
    out["unmatched"] = json!(plan.unmatched);
    Ok(out)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DriverSwapArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// The device being replaced.
    pub old: u32,
    /// The device replacing it, already added (add_driver) in the same room.
    pub new: u32,
    /// Corrections to the plan: each old connection (its owner item and connection id) to a
    /// new one, or to nothing to leave that wiring on the old device.
    #[serde(default)]
    pub overrides: Vec<SwapOverride>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SwapOverride {
    pub from_owner: u32,
    pub from_id: u32,
    /// Leave both out to keep this wiring on the old device.
    #[serde(default)]
    pub to_owner: Option<u32>,
    #[serde(default)]
    pub to_id: Option<u32>,
}

fn swap_plan_for(snap: &c4::director::Snapshot, cat: &c4::Catalog, a: &DriverSwapArgs) -> AppResult<c4::swap::SwapPlan> {
    let overrides = a
        .overrides
        .iter()
        .map(|o| ((o.from_owner, o.from_id), o.to_owner.zip(o.to_id)))
        .collect();
    c4::swap::plan(&snap.project, cat, a.old, a.new, &overrides).map_err(AppError::Other)
}

/// How one device's wiring, settings and name would move onto another: read-only.
pub async fn plan_driver_swap(app: &Arc<App>, a: DriverSwapArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    // Fresh: the new device was usually added a moment ago.
    let (snap, cat) = (s.snapshot(true).await?, s.catalog(true).await?);
    let plan = swap_plan_for(&snap, &cat, &a)?;
    let ops = c4::swap::ops(&plan);
    let mut out = json!(plan);
    out["old_name"] = json!(snap.project.name_of(a.old));
    out["new_name"] = json!(snap.project.name_of(a.new));
    out["changes"] = json!(ops.len());
    Ok(out)
}

/// Propose the swap's rewiring as one approval. The old device stays, unwired and renamed.
pub async fn apply_driver_swap(app: &Arc<App>, a: DriverSwapArgs, source: &str) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let (snap, cat) = (s.snapshot(true).await?, s.catalog(true).await?);
    let plan = swap_plan_for(&snap, &cat, &a)?;
    let ops = c4::swap::ops(&plan);
    if ops.is_empty() {
        return Err(AppError::Other("nothing to move: the old device has no wiring, settings or name the new one lacks".into()));
    }
    let mut why = format!("Swap “{}” onto “{}”", snap.project.name_of(a.old), snap.project.name_of(a.new));
    let left = c4::swap::left_behind(&plan).count();
    if left > 0 {
        why.push_str(&format!("; {} stay on the old device", plural(left, "connection")));
    }
    if !plan.code.is_empty() {
        why.push_str(&format!("; {} to redo by hand", plural(plan.code.len(), "programming line")));
    }
    if let Some(r) = a.reason {
        why = format!("{why}. {r}");
    }
    let r = approvals::propose_reviewed(app, a.director.as_deref(), ops, Some(why), source).await?;
    let mut out = outcome(&r);
    out["notes"] = json!(plan.notes);
    Ok(out)
}

fn plural(n: usize, what: &str) -> String {
    if n == 1 { format!("1 {what}") } else { format!("{n} {what}s") }
}

pub async fn controller_drivers(app: &Arc<App>, a: DirectorArg) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let b = app.broker(&s).await?;
    let list = b.list_drivers().await.map_err(|e| AppError::Other(e.to_string()))?;
    Ok(json!({ "drivers": list }))
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct DownloadLogsArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// Save it here instead of under `logs/` (the app's Save dialog).
    #[serde(default)]
    #[schemars(skip)]
    pub path: Option<String>,
}

/// Download a controller snapshot (its logs), as Composer's Device Logs › Download does, to
/// `path` or under `logs/` in openComposer's data folder. Changes nothing in the project.
pub async fn download_logs(app: &Arc<App>, a: DownloadLogsArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let b = app.broker(&s).await?;
    let (name, bytes) = b.snapshot().await.map_err(|e| AppError::Other(e.to_string()))?;
    let files = zip::ZipArchive::new(std::io::Cursor::new(&bytes))
        .map_err(|e| AppError::Other(format!("the controller's snapshot isn't a readable zip: {e}")))?
        .len();
    let path = match a.path {
        Some(p) => std::path::PathBuf::from(p),
        None => {
            let dir = app.paths.data.join("logs");
            std::fs::create_dir_all(&dir).map_err(|e| AppError::Other(format!("can't create {}: {e}", dir.display())))?;
            dir.join(&name)
        }
    };
    std::fs::write(&path, &bytes).map_err(|e| AppError::Other(format!("can't save {}: {e}", path.display())))?;
    Ok(json!({ "path": path.display().to_string(), "name": name, "kb": (bytes.len() as u64).div_ceil(1024), "files": files }))
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct OsUpdatesArgs {
    /// Director id, name or host. Omit for the active Director.
    #[serde(default)]
    pub director: Option<String>,
    /// A release from `available` to describe instead of the newest.
    #[serde(default)]
    pub release: Option<String>,
}

type Offered = (&'static str, &'static str, c4::updates::Release);

/// The controller's OS as Composer asks the catalog about it: the agent's full string
/// (`4.2.1.757028-res`) when it reported the controller. Without the suffix the catalog also
/// lists `+Composer` builds.
fn os_version(d: &c4::Director, devices: &[c4::updates::DeviceStatus]) -> String {
    devices.iter().find(|s| s.id == d.info.device_id).map(|s| s.version.clone()).unwrap_or_else(|| d.info.version.clone())
}

/// The controller releases each catalog offers for the controller's OS, as Composer's Update
/// Manager lists them (one catalog per its dropdown), newest first. Composer looks the list up
/// with the controller's identity and Control4 may hold some releases back; this asks
/// anonymously, so the controller has the last word when it fetches one.
async fn offered(app: &Arc<App>, version: &str) -> AppResult<(Vec<Offered>, Vec<String>)> {
    use c4::updates::{CONTROLLER_CATALOGS, Catalog, controller_releases};
    // One catalog being down shouldn't hide what the other offers.
    let (mut out, mut errors) = (Vec::new(), Vec::new());
    for (label, endpoint) in CONTROLLER_CATALOGS {
        match Catalog::at(app.http.clone(), endpoint).versions(version).await {
            Ok(names) => out.extend(controller_releases(&names).into_iter().map(|r| (label, endpoint, r))),
            Err(e) => errors.push(format!("{label}: {e}")),
        }
    }
    if out.is_empty() && !errors.is_empty() {
        return Err(AppError::Other(errors.join("; ")));
    }
    out.sort_by_key(|(_, _, r)| std::cmp::Reverse(r.version));
    Ok((out, errors))
}

/// Every device the Update Manager agent updates (controllers, touch screens), as it reports them.
async fn os_devices(d: &c4::Director, agent: u32) -> AppResult<Vec<c4::updates::DeviceStatus>> {
    let mark = d.ui.mark();
    d.os_update_status(agent).await?;
    // One `device_status` per device, all within a moment of the first.
    let (_, came) = d.ui_replies(agent, mark, Some("device_status"), None, Duration::from_secs(10)).await;
    if !came {
        return Err(AppError::Other("the Update Manager agent didn't report its devices within 10 s; try again".into()));
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut out: Vec<c4::updates::DeviceStatus> = Vec::new();
    for m in d.ui.since(agent, mark).iter().filter(|m| m.command == "device_status") {
        if let Some(s) = c4::updates::DeviceStatus::from_params(&m.params) {
            out.retain(|o| o.id != s.id);
            out.push(s);
        }
    }
    Ok(out)
}

/// The controller OS releases Control4's update catalogs offer this system, which of its devices
/// each would update, and what the newest (or `release`) installs on each. Read-only.
pub async fn os_updates(app: &Arc<App>, a: OsUpdatesArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let snap = s.snapshot(false).await?;
    let p = &snap.project;
    let info = &s.director.info;
    // Without the agent (a Virtual Director) only the controller's own version is known.
    let devices = match c4::updates::find_agent(p) {
        Some(agent) => os_devices(&s.director, agent).await?,
        None => vec![],
    };
    let (available, errors) = offered(app, &os_version(&s.director, &devices)).await?;
    let name = |d: &c4::updates::DeviceStatus| p.name_of(d.id);
    let updates = |r: &c4::updates::Release| devices.iter().filter(|d| d.changes_with(r)).map(name).collect::<Vec<_>>();

    let chosen = match &a.release {
        Some(want) => Some(
            available
                .iter()
                .find(|(_, _, r)| &r.name == want)
                .ok_or_else(|| AppError::Other(format!("{want} isn't offered for this controller; pick one from `available`")))?,
        ),
        None => available.first(),
    };
    let target = match chosen {
        Some((label, endpoint, r)) => {
            let catalog = c4::updates::Catalog::at(app.http.clone(), endpoint);
            let models = c4::updates::summarize(&catalog.packages(&r.name).await.map_err(|e| AppError::Other(e.to_string()))?);
            // `packages` null: the release has nothing for that model, so the agent can't update it.
            let rows: Vec<Value> = devices
                .iter()
                .filter(|d| d.changes_with(r))
                .map(|d| json!({ "device": name(d), "from": d.version, "packages": models.iter().find(|m| m.device == d.model) }))
                .collect();
            json!({ "release": r.name, "catalog": label, "updates": rows })
        }
        None => Value::Null,
    };
    let devices_json: Vec<Value> = devices
        .iter()
        .map(|d| json!({ "id": d.id, "name": name(d), "model": d.model, "address": d.address, "version": d.version, "online": d.online, "state": d.state }))
        .collect();
    Ok(json!({
        "controller": { "version": info.version },
        "devices": devices_json,
        "available": available.iter().map(|(label, _, r)| json!({ "release": r.name, "catalog": label, "updates": updates(r) })).collect::<Vec<_>>(),
        "target": target,
        "catalog_errors": errors,
    }))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StartOsUpdateArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// A release from os_updates' `available`, e.g. 4.2.1.757028-res.
    pub release: String,
    #[serde(default)]
    pub reason: Option<String>,
    /// Seconds to wait for the agent to accept or refuse it, up to 120. Default 30.
    #[serde(default = "thirty")]
    pub wait_secs: u64,
}

fn thirty() -> u64 {
    30
}

/// Install a controller OS release on the system's devices, as Composer's Update Manager does:
/// the release must be one a catalog offers, from that catalog. Devices already on it are left
/// alone. One approved change; the controller downloads and installs it and reboots the devices.
pub async fn start_os_update(app: &Arc<App>, a: StartOsUpdateArgs, source: &str) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    app.ensure_writable(&app.resolve_director(a.director.as_deref())?)?;
    let snap = s.snapshot(false).await?;
    let p = &snap.project;
    let agent = c4::updates::find_agent(p).ok_or_else(|| {
        AppError::Other(format!("this project has no Update Manager agent ({}), so it can't be updated from here", c4::updates::AGENT_DRIVER))
    })?;
    let devices = os_devices(&s.director, agent).await?;
    let (available, _) = offered(app, &os_version(&s.director, &devices)).await?;
    let (_, catalog, release) = available
        .iter()
        .find(|(_, _, r)| r.name == a.release)
        .ok_or_else(|| AppError::Other(format!("{} isn't offered for this controller; call os_updates for what is", a.release)))?;
    if let Some(busy) = devices.iter().find(|d| d.state != "Idle") {
        return Err(AppError::Other(format!("{} is {}; wait until it's idle", p.name_of(busy.id), busy.state.to_lowercase())));
    }
    let changes: Vec<String> = devices
        .iter()
        .filter(|d| d.changes_with(release))
        .map(|d| format!("{} ({})", p.name_of(d.id), d.version.trim_end_matches("-res")))
        .collect();
    if changes.is_empty() {
        return Ok(json!({ "status": "not_updated", "message": format!("Every device is already on {}.", release.name) }));
    }
    let op = Op::StartOsUpdate { agent, release: release.name.clone(), catalog: catalog.to_string(), changes };
    let mark = s.director.ui.mark();
    let r = approvals::propose(app, a.director.as_deref(), vec![op], a.reason, source).await?;
    let mut out = outcome(&r);
    if r.status != Status::Applied || a.wait_secs == 0 {
        return Ok(out);
    }
    // The agent refuses at once with an `ERROR:` message, or says what it will fetch (`update_info`).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(a.wait_secs.min(120));
    let (messages, error, started) = loop {
        let got = s.director.ui.since(agent, mark);
        let messages: Vec<String> = got.iter().filter(|m| m.command == "info_message").filter_map(|m| m.params.get("message").cloned()).collect();
        let error = messages.iter().find(|m| m.starts_with("ERROR")).cloned();
        let started = got.iter().any(|m| m.command == "update_info");
        if error.is_some() || started || tokio::time::Instant::now() >= deadline {
            break (messages, error, started);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    out["messages"] = json!(messages);
    out["started"] = json!(started);
    out["note"] = json!(match (&error, started) {
        (Some(e), _) => format!("The Update Manager agent refused it: {e}"),
        (None, true) => "Updating. Devices restart when done; call os_updates to see their state.".to_string(),
        (None, false) => "The agent hasn't answered yet; call os_updates to see whether devices are updating.".to_string(),
    });
    Ok(out)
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
                None => online_driver(app, &a.filename).await.map_err(|e| {
                    AppError::Other(format!(
                        "{e}. It isn't on this controller, in the driver library or on another connected \
                         Director either; import the file into the library first."
                    ))
                })?,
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
    /// Seconds to watch after sending (default 0: answer at once; at most 60). The answer then
    /// has a `timeline` of the variable changes and Lua output that followed, in order.
    #[serde(default)]
    pub watch_seconds: Option<u64>,
    /// Devices to watch (device, proxy or room ids); default the device the command went to.
    /// A proxy's driver prints under the protocol device, so name both to see its Lua output.
    #[serde(default)]
    pub watch_devices: Vec<u32>,
}

/// Send a command to a device right now (Composer's device control). It acts on real
/// equipment: from the app's own controls it is sent at once; from an assistant it is an
/// approval like any other change. Refused on read-only Directors either way.
pub async fn send_command(app: &Arc<App>, a: CommandArgs, source: &str) -> AppResult<Value> {
    let saved = app.resolve_director(a.director.as_deref())?;
    app.ensure_writable(&saved)?;
    // Commands operate equipment, like a remote; they change nothing in the project, so they
    // run straight away from any source (the activity log records who sent what). A read-only
    // Director still refuses them above.
    let _ = source;
    let watch = std::time::Duration::from_secs(a.watch_seconds.unwrap_or(0).min(60));
    let mut devices = if a.watch_devices.is_empty() { vec![a.device] } else { a.watch_devices };
    devices.sort_unstable();
    devices.dedup();
    let op = Op::SendCommand { device: a.device, command: a.command, params: a.params };
    let s = app.session(Some(&saved.id)).await?;
    // Marked before sending, so what the command sets off is told apart from what came before.
    let (lua_mark, variable_mark) = (s.director.lua.mark(), s.director.variables.mark());
    let sent = std::time::Instant::now();
    let r = op.apply(&s.director, None).await?;
    let reply_ms = sent.elapsed().as_millis();
    let mut out = json!({ "status": "sent", "reply": r.notes.iter().map(|n| c4::director::reply_json(n)).collect::<Vec<_>>() });
    if watch.is_zero() {
        return Ok(out);
    }
    tokio::time::sleep(watch.saturating_sub(sent.elapsed())).await;
    let ms = |at: std::time::Instant| at.saturating_duration_since(sent).as_millis();
    let mut timeline: Vec<(u128, Value)> = Vec::new();
    for d in &devices {
        let names = variable_names(&s, *d).await;
        let (changes, _) = s.director.variables.snapshot(&[*d]);
        for c in changes.into_iter().filter(|c| c.seq > variable_mark) {
            let name = names.get(&c.variable).cloned();
            timeline.push((ms(c.at), json!({ "ms": ms(c.at), "device": d, "variable": c.variable, "name": name, "value": c.value })));
        }
        for l in s.director.lua.lines(*d, None).into_iter().filter(|l| l.seq > lua_mark) {
            timeline.push((ms(l.at), json!({ "ms": ms(l.at), "device": d, "lua": l.text })));
        }
    }
    timeline.sort_by_key(|(at, _)| *at);
    out["reply_ms"] = json!(reply_ms);
    out["watched_seconds"] = json!(watch.as_secs());
    out["watched_devices"] = json!(devices);
    out["timeline"] = Value::Array(timeline.into_iter().map(|(_, e)| e).collect());
    if out["timeline"].as_array().is_some_and(Vec::is_empty) {
        out["hint"] = json!("Nothing changed and nothing printed on the watched devices. A proxy's driver prints under \
            its protocol device, and most drivers print only with their debug property on; watch both, or a longer time. \
            A proxy ignores a command or param name it doesn't know, without an error, so check the names too.");
    }
    Ok(out)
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
pub struct HistoryArgs {
    #[serde(default)]
    pub director: Option<String>,
    /// Only this device's records (a proxy or device id, as the records name it).
    #[serde(default)]
    pub device: Option<u32>,
    /// Only this category, e.g. `Lock`, `Locks & Sensors`, `Identity`.
    #[serde(default)]
    pub category: Option<String>,
    /// Only records from this time on, ms since the epoch.
    #[serde(default)]
    pub since_ms: Option<u64>,
    /// How many records, newest first. Default 20, at most 200.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Skip this many of the newest records first (paging).
    #[serde(default)]
    pub offset: Option<u32>,
}

/// The History agent's records, newest first: what Composer's History Agent › History Data
/// and the app's History list show (lock and door changes, sign-ins, driver updates, …).
/// Read-only.
pub async fn history(app: &Arc<App>, a: HistoryArgs) -> AppResult<Value> {
    let s = app.session(a.director.as_deref()).await?;
    let snap = s.snapshot(false).await?;
    let agent = snap
        .project
        .items
        .values()
        .find(|i| i.driver.as_deref().is_some_and(|d| d.eq_ignore_ascii_case("control4_agent_history.c4i")))
        .map(|i| i.id)
        .ok_or_else(|| AppError::Other("this project has no History agent".into()))?;
    let (device, since) = (a.device.map(|d| d.to_string()), a.since_ms.map(|t| t.to_string()));
    let mut filters: Vec<(&str, &str)> = Vec::new();
    if let Some(d) = &device {
        filters.push(("DEVICE_ID", d));
    }
    if let Some(c) = &a.category {
        filters.push(("CATEGORY", c));
    }
    if let Some(t) = &since {
        filters.push(("BEGIN_TS", t));
    }
    let limit = a.limit.unwrap_or(20).clamp(1, 200);
    let page = s.director.history_events(agent, &filters, limit, a.offset.unwrap_or(0)).await?;
    Ok(json!({ "agent": agent, "events": page }))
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
    crate::agent_views::view(&s.director, &snap.project, &snap.agents, &cat, a.id).await
}

/// The web tabs a device's driver declares, as URLs to open in the app (see `webui`).
pub async fn driver_tabs(app: &Arc<App>, a: TabsArgs) -> AppResult<Value> {
    crate::webui::tabs(app, a.director.as_deref(), a.device).await
}
