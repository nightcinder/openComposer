//! Every change to a Director goes through here, whoever asks for it.
//!
//! 1. The ops are applied to a fresh snapshot in memory; anything that doesn't apply
//!    cleanly is refused before a person is asked.
//! 2. The predicted semantic diff becomes an approval card in the app.
//! 3. On approval the current project is saved as a restore point, the ops run, the
//!    project is read back, and the real diff is checked against the prediction.
//!
//! The caller (an MCP client, the in-app agent, or the UI) waits for the outcome.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use c4::diff::{Change, Diff, DiffOptions, diff};
use c4::director::{Applied, Snapshot};
use c4::model::{REDACTED, is_sensitive_property};
use c4::Op;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::backups;
use crate::config::AccessMode;
use crate::state::{App, AppError, AppResult, Session};

const DECISION_TIMEOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Denied,
    Expired,
    Applying,
    Applied,
    Failed,
}

#[derive(Clone, Debug, Serialize)]
pub struct Verification {
    /// Predicted changes that happened.
    pub matched: usize,
    /// Predicted changes that did not happen.
    pub missing: Vec<String>,
    /// Changes nobody predicted: usually Director's own follow-ups (proxies, auto-made
    /// connections, driver variables), shown so nothing happens unseen.
    pub side_effects: Diff,
}

#[derive(Clone, Debug, Serialize)]
pub struct Approval {
    pub id: String,
    pub created: DateTime<Utc>,
    pub decided: Option<DateTime<Utc>>,
    pub director_id: String,
    pub director_name: String,
    pub project: String,
    pub source: String,
    pub reason: Option<String>,
    pub ops: Vec<Op>,
    pub descriptions: Vec<String>,
    pub diff: Diff,
    pub status: Status,
    pub note: Option<String>,
    pub error: Option<String>,
    pub applied: Vec<Applied>,
    pub restore_point: Option<String>,
    pub verification: Option<Verification>,
    /// Whether this applied change can be undone, and what an undo would leave as it is.
    pub undo: Option<UndoInfo>,
    /// The change this one undid.
    pub undo_of: Option<String>,
    /// What each driver file being installed or updated is, read from the file itself.
    pub drivers: Vec<DriverFile>,
}

/// A driver file an approval puts on the controller, as the card shows it: what's inside,
/// where it came from, and what it replaces.
#[derive(Clone, Debug, Serialize)]
pub struct DriverFile {
    pub filename: String,
    /// The driver's own name, manufacturer, model and version, from its driver.xml.
    pub name: Option<String>,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub version: Option<i64>,
    pub control_method: Option<String>,
    pub kb: u64,
    pub source: String,
    /// The version already on the controller, when one is (None if it isn't, or it couldn't
    /// be asked).
    pub installed_version: Option<i64>,
    pub installed: Option<bool>,
    /// Devices in the project running this driver now.
    pub in_use: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct UndoInfo {
    /// Changes an undo would propose (0: nothing can be undone with changes; use the restore point).
    pub changes: usize,
    pub not_undone: Vec<String>,
    /// The approval that undid it, once one was applied.
    pub undone_by: Option<String>,
}

/// The project before and after an applied change, kept so it can be undone.
struct Basis {
    id: String,
    before: Arc<Snapshot>,
    after: Arc<Snapshot>,
}

/// Changes that can still be undone. Snapshots hold the whole project, so keep a few.
const UNDO_DEPTH: usize = 10;

#[derive(Default)]
pub struct Approvals {
    all: Mutex<Vec<Approval>>,
    waiters: Mutex<HashMap<String, oneshot::Sender<(bool, Option<String>)>>>,
    bases: Mutex<Vec<Basis>>,
}

impl Approvals {
    pub fn list(&self) -> Vec<Approval> {
        self.all.lock().unwrap().iter().rev().cloned().collect()
    }

    pub fn get(&self, id: &str) -> Option<Approval> {
        self.all.lock().unwrap().iter().find(|a| a.id == id).cloned()
    }

    /// Record the user's decision. Returns false if nothing was waiting.
    pub fn decide(&self, id: &str, approve: bool, note: Option<String>) -> bool {
        match self.waiters.lock().unwrap().remove(id) {
            Some(tx) => tx.send((approve, note)).is_ok(),
            None => false,
        }
    }

    /// Keep what undoing an applied change needs, and say what an undo would do.
    fn keep_for_undo(&self, id: &str, ops: &[Op], before: Arc<Snapshot>, after: Arc<Snapshot>) -> UndoInfo {
        let plan = c4::undo::plan(
            ops,
            c4::undo::State { project: &before.project, agents: &before.agents },
            c4::undo::State { project: &after.project, agents: &after.agents },
        );
        let mut bases = self.bases.lock().unwrap();
        bases.push(Basis { id: id.into(), before, after });
        if bases.len() > UNDO_DEPTH {
            bases.remove(0);
        }
        UndoInfo { changes: plan.ops.len(), not_undone: plan.not_undone, undone_by: None }
    }

    /// Give up on a card nobody decided. Nothing runs afterwards: the waiter is gone, and a card
    /// that was already decided stays as it is.
    fn expire(&self, app: &App, id: &str) -> Option<Approval> {
        self.waiters.lock().unwrap().remove(id);
        self.update(app, id, |a| {
            if a.status == Status::Pending {
                a.status = Status::Expired;
                a.decided = Some(Utc::now());
            }
        })
    }

    fn update(&self, app: &App, id: &str, f: impl FnOnce(&mut Approval)) -> Option<Approval> {
        let mut all = self.all.lock().unwrap();
        let a = all.iter_mut().find(|a| a.id == id)?;
        f(a);
        let out = a.clone();
        drop(all);
        app.emit("approval", &out);
        Some(out)
    }
}

/// Mask credential-like property values before a diff is shown or returned.
pub fn redact(mut d: Diff) -> Diff {
    for c in &mut d.changes {
        if let Change::PropertyChanged { property, from, to, .. } = c {
            if is_sensitive_property(property) {
                for v in [from, to] {
                    if v.as_deref().is_some_and(|s| !s.is_empty()) {
                        *v = Some(REDACTED.into());
                    }
                }
            }
        }
    }
    d
}

/// Propose ops on a Director, wait for a decision, apply, verify.
pub async fn propose(app: &Arc<App>, director: Option<&str>, ops: Vec<Op>, reason: Option<String>, source: &str) -> AppResult<Approval> {
    propose_with(app, director, ops, reason, source, None, false).await
}

/// [`propose`], but always shown as a card, even on an auto-apply Director: for a batch
/// worked out by openComposer (a scene import) rather than one the user or agent wrote out.
pub async fn propose_reviewed(app: &Arc<App>, director: Option<&str>, ops: Vec<Op>, reason: Option<String>, source: &str) -> AppResult<Approval> {
    propose_with(app, director, ops, reason, source, None, true).await
}

/// Propose the undo of an applied change: the ops that take the project back, approved like
/// any change. What ops can't put back is listed; the restore point covers the rest.
pub async fn undo(app: &Arc<App>, id: &str, reason: Option<String>, source: &str) -> AppResult<Approval> {
    let a = app.approvals.get(id).ok_or_else(|| AppError::Other(format!("no change {id} in this session")))?;
    if a.status != Status::Applied {
        return Err(AppError::Other("only an applied change can be undone".into()));
    }
    if let Some(by) = a.undo.as_ref().and_then(|u| u.undone_by.clone()) {
        return Err(AppError::Other(format!("this change was already undone (by {by})")));
    }
    let basis = {
        let bases = app.approvals.bases.lock().unwrap();
        bases.iter().find(|b| b.id == id).map(|b| (b.before.clone(), b.after.clone()))
    };
    let restore = a.restore_point.as_deref().map(|r| format!(" Load its restore point instead: {r}")).unwrap_or_default();
    let Some((before, after)) = basis else {
        return Err(AppError::Other(format!("only the last {UNDO_DEPTH} changes made in this session can be undone.{restore}")));
    };
    let live = app.session(Some(&a.director_id)).await?.snapshot(true).await?;
    let plan = c4::undo::plan_on(
        &a.ops,
        c4::undo::State { project: &before.project, agents: &before.agents },
        c4::undo::State { project: &after.project, agents: &after.agents },
        &live.agents,
    );
    if plan.ops.is_empty() {
        return Err(AppError::Other(format!("nothing in this change can be undone with changes ({}).{restore}", plan.not_undone.join("; "))));
    }
    let title = a.descriptions.first().cloned().unwrap_or_else(|| "a change".into());
    let mut why = format!("Undo “{title}”");
    if !plan.not_undone.is_empty() {
        why.push_str(&format!(". Not put back: {}", plan.not_undone.join("; ")));
    }
    if let Some(r) = reason {
        why = format!("{why}. {r}");
    }
    let r = propose_with(app, Some(&a.director_id), plan.ops, Some(why), source, Some(id.to_string()), true).await?;
    if r.status == Status::Applied {
        app.approvals.update(app, id, |a| {
            if let Some(u) = a.undo.as_mut() {
                u.undone_by = Some(r.id.clone());
            }
        });
    }
    Ok(r)
}

async fn propose_with(
    app: &Arc<App>,
    director: Option<&str>,
    mut ops: Vec<Op>,
    reason: Option<String>,
    source: &str,
    undo_of: Option<String>,
    // Show a card even on an auto-apply Director (an undo, a scene import).
    always_ask: bool,
) -> AppResult<Approval> {
    if ops.is_empty() {
        return Err(AppError::Other("no changes were given".into()));
    }
    let saved = app.resolve_director(director)?;
    app.ensure_writable(&saved)?;
    let session = app.session(Some(&saved.id)).await?;
    let _turn = session.write_lock.lock().await;

    let before = session.snapshot(true).await?;
    let catalog = with_runtime_connections(&session, &ops, session.catalog(false).await?).await;
    // What the changes are checked and predicted against: the snapshot plus the variables the
    // devices they program on created while running, which the project file leaves out. The
    // before and predicted projects both have them, so they don't show in the diff.
    let base = with_runtime_variables(&session, &ops, &before.project).await;
    // Programming lines get their text and variable types from the project and drivers.
    let n = ops.len();
    for (i, op) in ops.iter_mut().enumerate() {
        c4::program::complete(op, &base, &catalog)
            .map_err(|e| AppError::Other(if n > 1 { format!("change {} of {n}: {e}", i + 1) } else { e }))?;
    }
    check_connections(&ops, &catalog, &base)?;
    check_properties(&ops, &catalog, &base)?;
    check_actions(&ops, &catalog, &base)?;
    check_code(&ops, &catalog, &base)?;
    check_drivers(app, &session, &ops).await?;
    check_keypads(&session, &ops, &base).await?;
    let names = catalog.names();
    let mut predicted = base.clone();
    let mut predicted_agents = before.agents.clone();
    let mut descriptions = Vec::new();
    // The id each new lighting scene is predicted to get, so later changes to it in the same
    // batch can be pointed at the id the agent really gives it.
    let mut new_scenes: Vec<Option<u32>> = Vec::new();
    for (i, op) in ops.iter_mut().enumerate() {
        // Against the project as the earlier changes leave it, as they will be applied.
        op.prepare(&predicted, &predicted_agents);
        descriptions.push(op.describe(&predicted, &predicted_agents));
        let free = match op {
            Op::AddLightingScene { agent, .. } => Some(c4::undo::free_scene_id(&predicted_agents, *agent)),
            _ => None,
        };
        new_scenes.push(free);
        op.predict(&mut predicted, &mut predicted_agents).map_err(|e| AppError::Other(format!("change {} of {n} can't be applied: {e}", i + 1)))?;
    }
    let predicted_diff = redact(diff(&base, &predicted, &before.agents, &predicted_agents, &names, DiffOptions { runtime: true }));
    // An undo puts things back as they were before the change; anything edited since then is
    // overwritten (or, for an added device, removed with what was wired to it). Say which.
    let mut reason = reason;
    if let Some(of) = &undo_of {
        let after = app.approvals.bases.lock().unwrap().iter().find(|b| &b.id == of).map(|b| b.after.clone());
        if let Some(after) = after {
            let since = diff(&after.project, &before.project, &after.agents, &before.agents, &names, DiffOptions::default());
            let clash = conflicts(&since, &predicted_diff);
            if !clash.is_empty() {
                let warn = format!(
                    "Changed since that change, and this undo touches it too: {}. Check the diff: undoing puts these back",
                    clash.join(", ")
                );
                reason = Some(match reason {
                    Some(r) => format!("{r}. {warn}"),
                    None => warn,
                });
            }
        }
    }

    let id = uuid::Uuid::new_v4().to_string();
    let approval = Approval {
        id: id.clone(),
        created: Utc::now(),
        decided: None,
        director_id: saved.id.clone(),
        director_name: saved.name.clone(),
        project: before.project.name.clone(),
        source: source.into(),
        reason,
        ops: ops.clone(),
        descriptions,
        diff: predicted_diff.clone(),
        status: Status::Pending,
        note: None,
        error: None,
        applied: vec![],
        restore_point: None,
        verification: None,
        undo: None,
        undo_of,
        drivers: driver_files(app, &session, &ops, &before.project).await,
    };
    app.approvals.all.lock().unwrap().push(approval.clone());

    // The user's own UI actions apply straight away, as a trusted ("auto") Director does; an
    // agent's change waits for its approval card — the card is there to review what an agent
    // proposed, not what the user did themselves. The `always_ask` batches (an undo, a driver
    // swap, a scene import) still show a card first so their diff can be checked, whoever asked.
    let from_ui = source == crate::commands::UI_SOURCE;
    let (approved, note) = if (saved.mode == AccessMode::Auto || from_ui) && !always_ask {
        (true, None)
    } else {
        let decision = (!app.headless).then(|| {
            let (tx, rx) = oneshot::channel();
            app.approvals.waiters.lock().unwrap().insert(id.clone(), tx);
            rx
        });
        app.emit("approval", &approval);
        app.emit("attention", serde_json::json!({ "kind": "approval", "id": id, "title": approval.descriptions.first() }));
        // Headless has no window to decide the card: return it pending (releasing the write
        // lock) and let it expire in the background, as it would have while waiting here.
        let Some(rx) = decision else {
            let (app, id) = (app.clone(), id.clone());
            tokio::spawn(async move {
                tokio::time::sleep(DECISION_TIMEOUT).await;
                app.approvals.expire(&app, &id);
            });
            return Ok(approval);
        };
        match tokio::time::timeout(DECISION_TIMEOUT, rx).await {
            Ok(Ok(d)) => d,
            _ => return Ok(app.approvals.expire(app, &id).unwrap_or(approval)),
        }
    };
    if !approved {
        let a = app.approvals.update(app, &id, |a| {
            a.status = Status::Denied;
            a.decided = Some(Utc::now());
            a.note = note;
        });
        return Ok(a.unwrap_or(approval));
    }
    app.approvals.update(app, &id, |a| {
        a.status = Status::Applying;
        a.decided = Some(Utc::now());
        a.note = note.clone();
    });

    if app.headless && ops.iter().any(Op::changes_project) {
        let (app2, saved2, before2) = (app.clone(), saved.clone(), before.clone());
        let version = session.director.info.version.clone();
        let label = format!("before change {id}");
        let backup = tokio::task::spawn_blocking(move || backups::save_snapshot(&app2, &saved2, &version, &before2, &label)).await;
        match backup.map_err(anyhow::Error::from).and_then(|result| result) {
            Ok(path) => {
                app.approvals.update(app, &id, |a| a.restore_point = Some(path.display().to_string()));
            }
            Err(e) => {
                let error = format!("could not save the restore point: {e}");
                app.approvals.update(app, &id, |a| {
                    a.status = Status::Failed;
                    a.error = Some(error.clone());
                });
                return Err(AppError::Other(error));
            }
        }
    }

    let (applied, error, ops) = apply_all(app, &session, ops, &new_scenes).await;
    let ok = error.is_none();
    if !applied.is_empty() || ok {
        session.invalidate().await;
        // Show the applied project right away. The restore point and the verification below are
        // bookkeeping; holding the view until they finish is what makes every edit feel laggy.
        app.emit("project-changed", serde_json::json!({ "director": saved.id }));
    }
    // Save the restore point off the critical path. It captures the pre-change snapshot we still
    // hold, so writing it after applying is fine — only a command or Action leaves nothing to put
    // back. The card's restore-point link fills in once the write lands.
    if !app.headless && ok && ops.iter().any(Op::changes_project) {
        let (app2, saved2, before2, id2) = (app.clone(), saved.clone(), before.clone(), id.clone());
        let version = session.director.info.version.clone();
        tokio::task::spawn_blocking(move || match backups::save_snapshot(&app2, &saved2, &version, &before2, "before change") {
            Ok(p) => { app2.approvals.update(&app2, &id2, |a| a.restore_point = Some(p.display().to_string())); }
            Err(e) => tracing::warn!("restore point not saved: {e}"),
        });
    }
    let mut undo = None;
    let verification = match session.snapshot(true).await {
        Ok(after) => {
            let names = session.names().await.unwrap_or(names);
            // Compare like with like: the prediction named the live variables of the devices
            // these changes program on, so name them in the project as it is now too.
            let now = with_runtime_variables(&session, &ops, &after.project).await;
            let actual = redact(diff(&base, &now, &before.agents, &after.agents, &names, DiffOptions::default()));
            if ok {
                undo = Some(app.approvals.keep_for_undo(&id, &ops, before.clone(), after));
            }
            Some(verify(&predicted_diff, actual))
        }
        Err(e) => {
            tracing::warn!("could not re-read project after applying: {e}");
            None
        }
    };
    let a = app.approvals.update(app, &id, |a| {
        a.status = if ok { Status::Applied } else { Status::Failed };
        a.error = error;
        a.applied = applied;
        // restore_point is filled in by the background task above once its write lands.
        a.verification = verification;
        a.undo = undo;
        a.ops = ops;
    });
    Ok(a.unwrap_or(approval))
}

/// `AddDevice` with a driver the controller doesn't have fails with a bare "Unable to
/// add device", so look first (when the web API is reachable) and say what to do.
/// Read each installed or updated driver file, and ask the controller which version it has.
async fn driver_files(app: &Arc<App>, session: &Session, ops: &[Op], p: &c4::Project) -> Vec<DriverFile> {
    let files: Vec<(&str, &str, &[u8])> = ops
        .iter()
        .filter_map(|o| match o {
            Op::InstallDriver { filename, source, bytes } | Op::UpdateDriver { filename, source, bytes, .. } => {
                Some((filename.as_str(), source.as_str(), bytes.as_slice()))
            }
            _ => None,
        })
        .collect();
    if files.is_empty() {
        return vec![];
    }
    let broker = app.broker(session).await.ok();
    let mut out = Vec::new();
    for (filename, source, bytes) in files {
        let meta = c4::drivers::LocalDriver::read(filename, bytes);
        let (installed, installed_version) = match &broker {
            Some(b) => match b.driver_info(filename).await {
                Ok(Some(v)) => (Some(true), v.get("version").and_then(|x| x.as_i64().or_else(|| x.as_str()?.parse().ok()))),
                Ok(None) => (Some(false), None),
                Err(_) => (None, None),
            },
            None => (None, None),
        };
        let in_use = p.devices_running(filename).count();
        let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
        out.push(DriverFile {
            filename: filename.into(),
            name: meta.as_ref().and_then(|m| some(&m.name)),
            manufacturer: meta.as_ref().and_then(|m| some(&m.manufacturer)),
            model: meta.as_ref().and_then(|m| some(&m.model)),
            version: meta.as_ref().and_then(|m| m.version),
            control_method: meta.as_ref().and_then(|m| some(&m.control_method)),
            kb: (bytes.len() as u64).div_ceil(1024),
            source: source.into(),
            installed,
            installed_version,
            in_use,
        });
    }
    out
}

async fn check_drivers(app: &Arc<App>, session: &Session, ops: &[Op]) -> AppResult<()> {
    let installing: Vec<&str> = ops
        .iter()
        .filter_map(|o| match o {
            Op::InstallDriver { filename, .. } => Some(filename.as_str()),
            _ => None,
        })
        .collect();
    let wanted: Vec<&str> = ops
        .iter()
        .filter_map(|o| match o {
            Op::AddDevice { driver, .. } if !installing.contains(&driver.as_str()) => Some(driver.as_str()),
            _ => None,
        })
        .collect();
    let removing: Vec<&str> = ops
        .iter()
        .filter_map(|o| match o {
            Op::RemoveDriverFile { filename } => Some(filename.as_str()),
            _ => None,
        })
        .collect();
    if wanted.is_empty() && removing.is_empty() {
        return Ok(());
    }
    if let Some(d) = removing.iter().find(|d| !c4::ops::is_driver_file_name(d)) {
        return Err(AppError::Other(c4::ops::OpError::BadDriverFile(d.to_string()).to_string()));
    }
    let Ok(broker) = app.broker(session).await else { return Ok(()) };
    for d in removing {
        if let Ok(None) = broker.driver_info(d).await {
            return Err(AppError::Other(format!("{d} isn't on this controller (controller_drivers lists the files it has)")));
        }
    }
    for d in wanted {
        if let Ok(None) = broker.driver_info(d).await {
            return Err(AppError::Other(format!(
                "{d} isn't on this controller yet; install it first with install_driver \
                 (from a file on this computer, a backup that contains it, or another Director)"
            )));
        }
    }
    Ok(())
}

/// A keypad's buttons live on its proxy, not in the project, so each button change is checked,
/// in order, against what the keypad reports now: a button that isn't there or one that would
/// overlap another is refused before the keypad gets a command it would mishandle.
async fn check_keypads(session: &Session, ops: &[Op], p: &c4::Project) -> AppResult<()> {
    let n = ops.len();
    let mut keypads: HashMap<u32, Vec<c4::keypad::KeypadButton>> = HashMap::new();
    for (i, op) in ops.iter().enumerate() {
        let Op::KeypadButton { keypad, change } = op else { continue };
        if !keypads.contains_key(keypad) {
            let reply = session.director.agent_read(*keypad, "GET_PROPERTIES", &[]).await?;
            let buttons = c4::keypad::parse_buttons(&reply).ok_or_else(|| {
                AppError::Other(format!(
                    "“{}” reports no keypad buttons; give the keypad's proxy (get_item on the keypad → children)",
                    p.name_of(*keypad)
                ))
            })?;
            keypads.insert(*keypad, buttons);
        }
        let buttons = keypads.get_mut(keypad).expect("read above");
        change.apply(buttons).map_err(|e| AppError::Other(if n > 1 { format!("change {} of {n}: {e}", i + 1) } else { e }))?;
    }
    Ok(())
}

/// Whether the controller has stopped listing a driver file it was just told to delete. Its
/// list can lag the DELETE by a moment (seen on a controller: a file still listed right after
/// the DELETE was gone on the next read), so look a few times before calling it still there.
async fn gone_from_store(b: &c4::broker::Broker, filename: &str) -> Result<bool, c4::broker::BrokerError> {
    for _ in 0..10 {
        if b.driver_info(filename).await?.is_none() {
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Ok(false)
}

/// Property values are checked against the driver's declared schema, as Composer's
/// property grid would restrict them.
fn check_properties(ops: &[Op], cat: &c4::Catalog, p: &c4::Project) -> AppResult<()> {
    for op in ops {
        let Op::SetProperty { device, name, value } = op else { continue };
        let who = p.name_of(*device);
        let Some(def) = cat.devices.get(device).and_then(|d| d.properties.iter().find(|x| x.name == *name)) else {
            return Err(AppError::Other(format!("“{who}” has no property “{name}” (get_item lists its properties)")));
        };
        if def.readonly {
            return Err(AppError::Other(format!("“{who}” property “{name}” is read-only; the driver sets it")));
        }
        // A DEVICE_SELECTOR's `items` are the c4i/c4z filters for the devices it offers; its
        // value is the chosen device ids, comma-separated (empty clears it).
        if def.prop_type.contains("DEVICE_SELECTOR") {
            for part in value.split(',').map(str::trim).filter(|x| !x.is_empty()) {
                if part.parse::<u32>().ok().and_then(|id| p.item(id)).is_none() {
                    return Err(AppError::Other(format!(
                        "“{name}” takes device ids, comma-separated; {part} is not a device in this project"
                    )));
                }
            }
            continue;
        }
        // A LIST property's `items` are only what driver.xml declared; the driver can replace the
        // choices at runtime (`C4:UpdatePropertyList`), so a value outside that static list may be
        // perfectly valid. Director is the authority when the change is applied, so don't refuse a
        // LIST value here — only enforce a genuinely fixed list for other item-bearing types.
        if !def.prop_type.contains("LIST") && !def.items.is_empty() && !def.items.iter().any(|i| i == value) {
            return Err(AppError::Other(format!("“{name}” must be one of: {}", def.items.join(", "))));
        }
        if def.prop_type.contains("INTEGER") || def.prop_type.contains("FLOAT") {
            let v: f64 = value.parse().map_err(|_| AppError::Other(format!("“{name}” needs a number")))?;
            let bound = |b: &Option<String>| b.as_deref().and_then(|x| x.parse::<f64>().ok());
            if bound(&def.minimum).is_some_and(|m| v < m) || bound(&def.maximum).is_some_and(|m| v > m) {
                return Err(AppError::Other(format!(
                    "“{name}” must be between {} and {}",
                    def.minimum.clone().unwrap_or_default(),
                    def.maximum.clone().unwrap_or_default()
                )));
            }
        }
    }
    Ok(())
}

/// Programming lines must hang off an event the device declares and send a command the
/// target declares (when it declares any — proxies' built-in commands aren't listed).
fn check_code(ops: &[Op], cat: &c4::Catalog, p: &c4::Project) -> AppResult<()> {
    for op in ops {
        let (device, event) = match op {
            Op::AddCode { device, event, .. }
            | Op::AddConditional { device, event, .. }
            | Op::AddElse { device, event, .. }
            | Op::AddControl { device, event, .. }
            | Op::AddVariableCommand { device, event, .. } => (device, event),
            _ => continue,
        };
        if let Some(d) = cat.devices.get(device) {
            if !d.events.is_empty() && !d.events.contains_key(event) {
                let have: Vec<String> = d.events.iter().map(|(id, n)| format!("{id} {n}")).collect();
                return Err(AppError::Other(format!(
                    "“{}” has no event {event}; its events are: {}",
                    p.name_of(*device),
                    have.join(", ")
                )));
            }
        }
        let Op::AddCode { target, command, .. } = op else { continue };
        if let Some(t) = cat.devices.get(target) {
            if !t.commands.is_empty() && !t.commands.iter().any(|c| c.name == *command) {
                let have: Vec<&str> = t.commands.iter().map(|c| c.name.as_str()).collect();
                return Err(AppError::Other(format!(
                    "“{}” has no command “{command}”; its commands are: {}",
                    p.name_of(*target),
                    have.join(", ")
                )));
            }
        }
    }
    Ok(())
}

fn check_actions(ops: &[Op], cat: &c4::Catalog, p: &c4::Project) -> AppResult<()> {
    for op in ops {
        let Op::RunAction { device, command } = op else { continue };
        let actions = cat.devices.get(device).map(|d| &d.actions);
        if !actions.is_some_and(|a| a.iter().any(|(_, c)| c == command)) {
            let have: Vec<String> = actions.into_iter().flatten().map(|(n, c)| format!("{n} ({c})")).collect();
            return Err(AppError::Other(format!(
                "“{}” has no action “{command}”{}",
                p.name_of(*device),
                if have.is_empty() { String::new() } else { format!("; its actions are: {}", have.join(", ")) }
            )));
        }
    }
    Ok(())
}

/// The project with the live variables of every device the changes test or set a variable
/// on. A device Director can't list keeps what the project file has, and `complete` then says
/// which variable it lacks.
async fn with_runtime_variables(session: &Session, ops: &[Op], p: &c4::Project) -> c4::Project {
    let mut devices: Vec<u32> = ops.iter().flat_map(c4::program::variable_devices).collect();
    // A line being removed, moved or switched on or off is described by its text, which can
    // name such variables too.
    for op in ops {
        let (Op::RemoveCode { device, event, id } | Op::MoveCode { device, event, id, .. } | Op::SetCodeEnabled { device, event, id, .. }) = op
        else {
            continue;
        };
        if let Some(line) = p.programming.get(&c4::model::event_key(*device, *event)).and_then(|c| c4::program::find(c, *id)) {
            devices.extend(c4::program::variable_devices_in(std::slice::from_ref(line)));
        }
    }
    devices.sort_unstable();
    devices.dedup();
    let mut base = p.clone();
    for d in devices {
        if let Ok(live) = session.director.live_variables(d).await {
            base.add_runtime_variables(live);
        }
    }
    base
}

/// A connection a driver adds at runtime isn't in its driver file, so the catalog lacks it.
/// For each device a new connection names a connection the catalog doesn't have, read what
/// Director has for it now, so [`check_connections`] sees the same connections Composer does.
async fn with_runtime_connections(session: &Session, ops: &[Op], catalog: Arc<c4::Catalog>) -> Arc<c4::Catalog> {
    let declared = |dev: u32, binding: u32| catalog.devices.get(&dev).is_some_and(|d| d.connections.iter().any(|c| c.id == binding));
    let mut missing: Vec<u32> = ops
        .iter()
        .filter_map(|op| match op {
            Op::AddConnection { consumer_device, consumer_binding, provider_device, provider_binding, .. } => Some([
                (*consumer_device, *consumer_binding),
                (*provider_device, *provider_binding),
            ]),
            _ => None,
        })
        .flatten()
        .filter(|(dev, binding)| !declared(*dev, *binding))
        .map(|(dev, _)| dev)
        .collect();
    missing.sort_unstable();
    missing.dedup();
    if missing.is_empty() {
        return catalog;
    }
    let mut merged = (*catalog).clone();
    for dev in missing {
        // A device Director can't list keeps the catalog's connections; check_connections then
        // says which connection it lacks.
        if let Ok(live) = session.director.live_connections(dev).await {
            merged.add_runtime_connections(dev, live);
        }
    }
    Arc::new(merged)
}

/// Director accepts `AddBinding` for connections that don't exist (and silently does
/// nothing), so check both ends against the drivers' declared connections first.
fn check_connections(ops: &[Op], cat: &c4::Catalog, p: &c4::Project) -> AppResult<()> {
    let declared = |dev: u32, binding: u32| cat.devices.get(&dev).and_then(|d| d.connections.iter().find(|c| c.id == binding));
    for op in ops {
        let Op::AddConnection { consumer_device, consumer_binding, provider_device, provider_binding, class, .. } = op else {
            continue;
        };
        for (dev, binding, want_consumer, role) in [
            (*consumer_device, *consumer_binding, true, "input"),
            (*provider_device, *provider_binding, false, "output"),
        ] {
            let Some(c) = declared(dev, binding) else {
                return Err(AppError::Other(format!(
                    "“{}” (#{dev}) has no connection #{binding}",
                    p.name_of(dev)
                )));
            };
            if c.consumer != want_consumer {
                return Err(AppError::Other(format!("“{}” connection “{}” is not an {role}", p.name_of(dev), c.name)));
            }
            if !c.classes.iter().any(|k| k.eq_ignore_ascii_case(class)) {
                return Err(AppError::Other(format!(
                    "“{}” connection “{}” doesn't carry {class} (it carries {})",
                    p.name_of(dev),
                    c.name,
                    c.classes.join(", ")
                )));
            }
            if let Some(proxy) = crate::views::proxy_connection_owner(p, cat, dev, c, class) {
                return Err(AppError::Other(format!(
                    "“{}” (#{dev}) has no {class} connection #{binding} — it belongs to its proxy #{proxy} “{}”",
                    p.name_of(dev),
                    p.name_of(proxy)
                )));
            }
        }
    }
    Ok(())
}

/// Apply the ops in order. Returns the ops as sent (a new scene's id corrected to the agent's).
async fn apply_all(app: &Arc<App>, session: &Session, mut ops: Vec<Op>, new_scenes: &[Option<u32>]) -> (Vec<Applied>, Option<String>, Vec<Op>) {
    let catalog = if ops.iter().any(|o| matches!(o, Op::AddRoom { .. } | Op::AddLocation { .. })) {
        session.catalog(false).await.ok()
    } else {
        None
    };
    let mut applied = Vec::new();
    let mut last_device: Option<u32> = None;
    let total = ops.len();
    // Ops already pointed at a real scene id, so a later new scene's prediction can't catch them.
    let mut retargeted = vec![false; total];
    for i in 0..total {
        // Resolve "the device added earlier in this batch" now that Director has its id.
        if let Op::AddNetworkBinding { device, .. } = &mut ops[i] {
            if *device == 0 {
                match last_device {
                    Some(d) => *device = d,
                    None => return (applied, Some("identify refers to a new device, but none was added before it".into()), ops),
                }
            }
        }
        // The scenes before a new one is added, so its id is the one that wasn't there.
        let scenes_before = match (&ops[i], new_scenes.get(i)) {
            (Op::AddLightingScene { agent, .. }, Some(Some(_))) => scene_list(session, *agent).await,
            _ => None,
        };
        let op = &ops[i];
        let result = match op {
            Op::InstallDriver { filename, bytes, .. } => match app.broker(session).await {
                Ok(b) => b
                    .install_driver(filename, bytes.clone())
                    .await
                    .map(|_| Applied { created: vec![], notes: vec![format!("installed {filename}")] })
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            },
            Op::RemoveDriverFile { filename } => match app.broker(session).await {
                Ok(b) => match b.delete_driver(filename).await {
                    // Read it back: only a file the controller no longer lists counts as deleted.
                    Ok(()) => match gone_from_store(&b, filename).await {
                        Ok(true) => Ok(Applied { created: vec![], notes: vec![format!("deleted {filename}")] }),
                        Ok(false) => Err(format!("the controller accepted deleting {filename} but still lists it 5 seconds later")),
                        Err(e) => Err(format!("{filename} was deleted, but reading the driver list back failed: {e}")),
                    },
                    Err(e) => Err(format!("{filename} couldn't be deleted, nothing changed: {e}")),
                },
                Err(e) => Err(e.to_string()),
            },
            Op::UpdateDriver { filename, bytes, agent, restart, .. } => match app.broker(session).await {
                Ok(b) => match b.install_driver(filename, bytes.clone()).await {
                    Ok(()) => session
                        .director
                        .update_driver(*agent, filename, *restart)
                        .await
                        .map(|_| Applied { created: vec![], notes: vec![format!("uploaded {filename} and asked the Driver Update agent to apply it")] })
                        // Half done: say which half, so nobody assumes the devices moved over.
                        .map_err(|e| {
                            format!("{filename} was uploaded, but the Driver Update agent didn't take the update ({e}); devices still run the old version")
                        }),
                    Err(e) => Err(format!("{filename} couldn't be uploaded, nothing changed: {e}")),
                },
                Err(e) => Err(e.to_string()),
            },
            Op::StartOsUpdate { agent, release, catalog, .. } => session
                .director
                .start_os_update(*agent, release, catalog)
                .await
                .map(|_| Applied { created: vec![], notes: vec![format!("asked the Update Manager agent to install {release}")] })
                .map_err(|e| e.to_string()),
            _ => op.apply(&session.director, catalog.as_ref().and_then(|c| c4::ops::template_for(c, op))).await.map_err(|e| e.to_string()),
        };
        match result {
            Ok(a) => {
                if matches!(op, Op::AddDevice { .. }) {
                    last_device = a.created.first().copied();
                }
                if let (Op::AddLightingScene { agent, name }, Some(Some(predicted))) = (op, new_scenes.get(i)) {
                    let (agent, predicted) = (*agent, *predicted);
                    let real = scene_list(session, agent).await.and_then(|now| new_scene_id(scenes_before.as_deref(), &now, name));
                    match real {
                        Some(real) if real != predicted => retarget_scene(&mut ops, &mut retargeted, i + 1, agent, predicted, real),
                        Some(_) => {}
                        None if ops[i + 1..].iter().any(|o| scene_of(o, agent) == Some(predicted)) => {
                            applied.push(a);
                            let msg = format!("change {} of {total} added a lighting scene, but the agent didn't list it, so the rest were not attempted", i + 1);
                            return (applied, Some(msg), ops);
                        }
                        None => {}
                    }
                }
                applied.push(a)
            }
            Err(e) => {
                let msg = if total > 1 { format!("change {} of {total} failed, the rest were not attempted: {e}", i + 1) } else { e };
                return (applied, Some(msg), ops);
            }
        }
    }
    (applied, None, ops)
}

/// The Advanced Lighting agent's scenes, as (id, name).
async fn scene_list(session: &Session, agent: u32) -> Option<Vec<(u32, String)>> {
    let list = session.director.agent_read(agent, "GET_SCENE_LIST", &[]).await.ok()?;
    Some(c4::agents::parse_scene_list(&list).into_iter().map(|s| (s.id, s.name)).collect())
}

/// The id the agent gave a scene just added as `name`: the one in `now` that wasn't in
/// `before`. Another scene may already have that name, so the name only picks between new
/// ones. Without a `before` list, fall back to the first scene with the name.
fn new_scene_id(before: Option<&[(u32, String)]>, now: &[(u32, String)], name: &str) -> Option<u32> {
    let named = |s: &(u32, String)| s.1.trim().eq_ignore_ascii_case(name.trim());
    let Some(before) = before else { return now.iter().find(|s| named(s)).map(|s| s.0) };
    let new: Vec<&(u32, String)> = now.iter().filter(|s| !before.iter().any(|b| b.0 == s.0)).collect();
    new.iter().find(|s| named(s)).or(if new.len() == 1 { new.first() } else { None }).map(|s| s.0)
}

/// What both diffs touch, by name: the items, agents and records changed since a change that
/// an undo of it would change again.
fn conflicts(since: &Diff, undo: &Diff) -> Vec<String> {
    let undo: BTreeSet<String> = undo.changes.iter().flat_map(subjects_of).map(|(k, _)| k).collect();
    let mut out: Vec<String> = Vec::new();
    for (k, label) in since.changes.iter().flat_map(subjects_of) {
        if undo.contains(&k) && !out.contains(&label) {
            out.push(label);
        }
    }
    out
}

/// What a change is about, as (key, name). Items are keyed by id, so a rename on either side
/// still matches; a record an agent keeps (a scene, a schedule entry) is its own subject, so
/// two different scenes on one agent don't clash.
fn subjects_of(c: &Change) -> Vec<(String, String)> {
    let item = |i: &c4::diff::ItemRef| (format!("item:{}", i.id), format!("“{}”", i.name));
    match c {
        Change::ItemAdded { item: i, .. }
        | Change::ItemRemoved { item: i, .. }
        | Change::ItemRenamed { item: i, .. }
        | Change::ItemMoved { item: i, .. }
        | Change::DriverChanged { item: i, .. }
        | Change::PropertyChanged { item: i, .. }
        | Change::NetworkAdded { item: i, .. }
        | Change::NetworkRemoved { item: i, .. }
        | Change::NetworkChanged { item: i, .. } => vec![item(i)],
        Change::VariableAdded { owner, .. }
        | Change::VariableRemoved { owner, .. }
        | Change::VariableChanged { owner, .. }
        | Change::ProgrammingChanged { owner, .. } => vec![item(owner)],
        Change::ConnectionAdded { connection: x } | Change::ConnectionRemoved { connection: x, .. } => {
            vec![item(&x.consumer.device), item(&x.provider.device)]
        }
        Change::ScheduleAdded { owner, name, .. }
        | Change::ScheduleRemoved { owner, name, .. }
        | Change::ScheduleChanged { owner, name, .. } => {
            vec![(format!("sched:{}:{}", owner.id, name.to_lowercase()), format!("the scheduled event “{name}”"))]
        }
        Change::AgentRecordAdded { owner, what, name, .. }
        | Change::AgentRecordRemoved { owner, what, name, .. }
        | Change::AgentRecordChanged { owner, what, name, .. } => {
            vec![(format!("rec:{}:{what}:{}", owner.id, name.to_lowercase()), format!("the {what} “{name}”"))]
        }
    }
}

fn scene_of(op: &Op, on: u32) -> Option<u32> {
    match op {
        Op::SetSceneLight { agent, scene, .. }
        | Op::RemoveSceneLight { agent, scene, .. }
        | Op::RenameLightingScene { agent, scene, .. }
        | Op::RemoveLightingScene { agent, scene } if *agent == on => Some(*scene),
        _ => None,
    }
}

/// Point the later changes to a new scene at the id the agent gave it.
fn retarget_scene(ops: &mut [Op], done: &mut [bool], start: usize, on: u32, from: u32, to: u32) {
    for (op, done) in ops.iter_mut().zip(done.iter_mut()).skip(start) {
        if *done {
            continue;
        }
        if let Op::SetSceneLight { agent, scene, .. }
        | Op::RemoveSceneLight { agent, scene, .. }
        | Op::RenameLightingScene { agent, scene, .. }
        | Op::RemoveLightingScene { agent, scene } = op
        {
            if *agent == on && *scene == from {
                *scene = to;
                *done = true;
            }
        }
    }
}

fn verify(predicted: &Diff, actual: Diff) -> Verification {
    let want: BTreeSet<String> = predicted.changes.iter().map(Change::key).collect();
    let got: BTreeSet<String> = actual.changes.iter().map(Change::key).collect();
    let mut side_effects = actual.clone();
    // Drivers re-encrypt stored credentials on every save; that churn can't be shown and isn't news.
    side_effects.changes.retain(|c| {
        !want.contains(&c.key()) && !matches!(c, Change::PropertyChanged { property, .. } if is_sensitive_property(property))
    });
    side_effects.summary = Default::default();
    let mut missing: Vec<String> = want.difference(&got).cloned().collect();
    // An event's programming is checked line by line: Director can answer a call and store
    // something else, or nothing (an Else it won't take still says result="1").
    let result = |lines: &[c4::diff::CodeLine]| -> Vec<(usize, String, bool)> {
        lines.iter().filter(|l| l.op != c4::diff::LineOp::Removed).map(|l| (l.depth, l.text.clone(), l.enabled)).collect()
    };
    for p in &predicted.changes {
        let Change::ProgrammingChanged { lines, .. } = p else { continue };
        let got = actual.changes.iter().find(|a| a.key() == p.key());
        if let Some(Change::ProgrammingChanged { lines: actual_lines, .. }) = got {
            if result(lines) != result(actual_lines) {
                missing.push(format!("{} (its lines came out differently than predicted)", p.key()));
            }
        }
    }
    Verification { matched: want.len() - missing.len(), missing, side_effects }
}

#[cfg(test)]
mod tests {
    use super::*;
    use c4::director::{Catalog, ConnectionDef, DeviceInfo};
    use c4::model::{Item, ItemKind, Project};
    use serde_json::json;

    #[tokio::test(start_paused = true)]
    async fn headless_pending_approval_expires() {
        let paths = crate::config::Paths { data: std::env::temp_dir().join(format!("oc-appr-{}", uuid::Uuid::new_v4())) };
        std::fs::create_dir(&paths.data).unwrap();
        let app = App::new_headless(paths.clone());
        let approval = Approval {
            id: "a".into(),
            created: Utc::now(),
            decided: None,
            director_id: String::new(),
            director_name: String::new(),
            project: String::new(),
            source: String::new(),
            reason: None,
            ops: vec![],
            descriptions: vec![],
            diff: Diff::default(),
            status: Status::Pending,
            note: None,
            error: None,
            applied: vec![],
            restore_point: None,
            verification: None,
            undo: None,
            undo_of: None,
            drivers: vec![],
        };
        app.approvals.all.lock().unwrap().push(approval);
        let task_app = app.clone();
        tokio::spawn(async move {
            tokio::time::sleep(DECISION_TIMEOUT).await;
            task_app.approvals.expire(&task_app, "a");
        });
        let status = || app.approvals.all.lock().unwrap()[0].status;
        tokio::time::sleep(DECISION_TIMEOUT - Duration::from_secs(1)).await;
        assert_eq!(status(), Status::Pending);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(status(), Status::Expired);
        assert!(app.approvals.all.lock().unwrap()[0].decided.is_some());
        let _ = std::fs::remove_dir_all(paths.data);
    }

    #[test]
    fn parent_connection_is_hidden_only_for_classes_owned_by_its_proxy() {
        let item = |id, kind, parent, children| Item {
            id,
            name: format!("Item {id}"),
            kind,
            parent,
            children,
            driver: None,
            properties: Default::default(),
        };
        let mut project = Project::default();
        project.items.insert(10, item(10, ItemKind::Device, None, vec![11]));
        project.items.insert(11, item(11, ItemKind::Proxy, Some(10), vec![]));
        project.items.insert(20, item(20, ItemKind::Device, None, vec![]));

        let connection = |consumer, conn_type, classes: &[&str]| ConnectionDef {
            id: 1,
            name: "Test connection".into(),
            consumer,
            conn_type,
            classes: classes.iter().map(|class| (*class).into()).collect(),
        };
        let mut catalog = Catalog::default();
        for (id, consumer) in [(10, true), (20, false)] {
            catalog.devices.insert(id, DeviceInfo {
                id,
                connections: vec![connection(consumer, 1, &["COORDINATOR", "RELAY"])],
                ..Default::default()
            });
        }
        let connect = |device, class: &str| Op::AddConnection {
            consumer_device: device, consumer_binding: 1,
            provider_device: 20, provider_binding: 1,
            class: class.into(), consumer_name: String::new(),
        };
        for (proxy, visible_classes) in [
            (connection(false, 1, &["TEMPERATURE_VALUE"]), json!(["COORDINATOR", "RELAY"])),
            (connection(false, 1, &["COORDINATOR"]), json!(["COORDINATOR", "RELAY"])),
            (connection(true, 1, &["TEMPERATURE_VALUE"]), json!(["COORDINATOR", "RELAY"])),
            (connection(true, 2, &["COORDINATOR"]), json!(["COORDINATOR", "RELAY"])),
            (connection(true, 1, &["relay"]), json!(["COORDINATOR"])),
            (connection(true, 1, &["COORDINATOR", "RELAY"]), json!([])),
        ] {
            catalog.devices.insert(11, DeviceInfo { id: 11, connections: vec![proxy], ..Default::default() });
            let view = crate::views::item(&project, &catalog, 10, &Default::default()).unwrap();
            let connections = view["connections"].as_array().unwrap();
            if visible_classes == json!([]) {
                assert!(connections.is_empty());
            } else {
                assert_eq!(connections.len(), 1);
                assert_eq!(connections[0]["classes"], visible_classes);
            }
            for class in ["COORDINATOR", "RELAY"] {
                let result = check_connections(&[connect(10, class)], &catalog, &project);
                if visible_classes.as_array().unwrap().contains(&json!(class)) {
                    result.unwrap();
                } else {
                    assert!(result.unwrap_err().to_string().contains("belongs to its proxy #11"));
                    check_connections(&[connect(11, class)], &catalog, &project).unwrap();
                }
            }
        }
    }

    #[test]
    fn subdriver_proxies_sharing_a_physical_connection_show_it_once() {
        let item = |id, kind, parent, children| Item {
            id, name: format!("Item {id}"), kind, parent, children, driver: None, properties: Default::default(),
        };
        let mut project = Project::default();
        // A Roku: one device with three subdriver proxies, each declaring the same HDMI output.
        project.items.insert(10, item(10, ItemKind::Device, None, vec![11, 12, 13]));
        for p in [11, 12, 13] {
            project.items.insert(p, item(p, ItemKind::Proxy, Some(10), vec![]));
        }
        project.items.insert(20, item(20, ItemKind::Device, None, vec![])); // a TV it feeds

        let hdmi_out = ConnectionDef { id: 2000, name: "HDMI Out".into(), consumer: false, conn_type: 1, classes: vec!["HDMI".into()] };
        let mut catalog = Catalog::default();
        for p in [11, 12, 13] {
            catalog.devices.insert(p, DeviceInfo { id: p, connections: vec![hdmi_out.clone()], ..Default::default() });
        }
        catalog.devices.insert(20, DeviceInfo {
            id: 20, connections: vec![ConnectionDef { id: 1, name: "HDMI In".into(), consumer: true, conn_type: 1, classes: vec!["HDMI".into()] }],
            ..Default::default()
        });
        // Only proxy 12 is actually wired to the TV.
        project.bindings.push(c4::model::Binding {
            consumer_device: 20, consumer_binding: 1, provider_device: 12, provider_binding: 2000,
            consumer_name: String::new(), classes: vec!["HDMI".into()],
        });

        let view = crate::views::item(&project, &catalog, 10, &Default::default()).unwrap();
        let children = view["children"].as_array().unwrap();
        // The HDMI port shows once — on the wired proxy — not once per subdriver.
        let with_conn: Vec<_> = children.iter().filter(|c| !c["connections"].as_array().unwrap().is_empty()).collect();
        assert_eq!(with_conn.len(), 1, "the shared connection is shown by one subdriver, not three");
        assert_eq!(with_conn[0]["id"], 12);
        let conn = &with_conn[0]["connections"].as_array().unwrap()[0];
        assert_eq!(conn["classes"], json!(["HDMI"]));
        assert_eq!(conn["connected_to"].as_array().unwrap().len(), 1);
    }

    fn light(scene: u32) -> Op {
        Op::SetSceneLight { agent: 3, scene, light: 900, steps: vec![], now: Default::default() }
    }

    #[test]
    fn a_new_scene_is_the_one_that_was_not_there() {
        let before = [(0, "Evening".to_string())];
        // A scene called "Evening" already exists; the undo re-adds another "Evening" as 3.
        let now = [(0, "Evening".to_string()), (3, "Evening".to_string())];
        assert_eq!(new_scene_id(Some(&before), &now, "evening"), Some(3));
        // The agent renamed it on the way in: still the only new one.
        assert_eq!(new_scene_id(Some(&before), &[(0, "Evening".into()), (4, "Evening 2".into())], "Evening"), Some(4));
        // No list from before: the name is all there is.
        assert_eq!(new_scene_id(None, &now, "Evening"), Some(0));
    }

    #[test]
    fn new_scene_ids_follow_the_agent() {
        // Two new scenes predicted as 1 and 2; the agent gives them 2 and 5.
        let mut ops = vec![light(1), light(2), light(7)];
        let mut done = vec![false; 3];
        retarget_scene(&mut ops, &mut done, 0, 3, 1, 2);
        retarget_scene(&mut ops, &mut done, 0, 3, 2, 5);
        let scenes: Vec<u32> = ops.iter().filter_map(|o| scene_of(o, 3)).collect();
        assert_eq!(scenes, [2, 5, 7], "the first scene's lights aren't moved to the second");
    }
}
