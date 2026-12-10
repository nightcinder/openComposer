//! The MCP server: streamable HTTP on the configured port, bearer-token protected.
//!
//! `/mcp` is for external clients (Claude Code, Codex, anything MCP); `/agent/mcp`
//! is the same tool set for the in-app agent, so approval cards can say who asked.
//! Stateless JSON responses (as in junohouse/core) keep it simple for every client.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Implementation, ServerCapabilities, ServerConfig};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ErrorData as McpError, ServerHandler, tool, tool_handler, tool_router};
use serde_json::{Value, json};

use crate::actions::{self, *};
use crate::state::{App, AppResult};

const INSTRUCTIONS: &str = "openComposer gives you a Control4 system the way Composer Pro sees it. \
Start with project_overview, then get_item for detail (properties, connections, events). \
Connections are bindings between a provider output and a consumer input of the same class. \
To change anything call propose_changes with a list of ops; the user reviews a project diff \
and approves or declines, and the result tells you what happened. Never assume a change \
was applied until the result says status=applied. Discovered network devices map to drivers \
through their SDDP search type (search_drivers with search_type).";

#[derive(Clone)]
pub struct OpenComposerMcp {
    app: Arc<App>,
    source: &'static str,
    tool_router: ToolRouter<Self>,
}

fn result(r: AppResult<Value>) -> Result<CallToolResult, McpError> {
    Ok(match r {
        Ok(v) if v.is_object() => CallToolResult::structured(v),
        Ok(v) => CallToolResult::structured(json!({ "result": v })),
        Err(e) => CallToolResult::structured_error(json!({ "error": e.to_string() })),
    })
}

impl OpenComposerMcp {
    pub fn new(app: Arc<App>, source: &'static str) -> Self {
        Self { app, source, tool_router: Self::tool_router() }
    }

    async fn run(&self, tool: &str, summary: String, f: impl Future<Output = AppResult<Value>>) -> Result<CallToolResult, McpError> {
        let t = Instant::now();
        let r = f.await;
        let ms = t.elapsed().as_millis() as u64;
        let detail = match &r {
            Ok(_) => summary,
            Err(e) => format!("{summary} — {e}"),
        };
        self.app.log(self.source, tool, detail, r.is_ok(), ms);
        result(r)
    }
}

#[tool_router]
impl OpenComposerMcp {
    #[tool(description = "List the Control4 Directors set up in openComposer, which is active, and their access mode.",
        annotations(read_only_hint = true))]
    async fn list_directors(&self) -> Result<CallToolResult, McpError> {
        let connected = self.app.connected().await;
        self.run("list_directors", String::new(), async { Ok(actions::list_directors(&self.app, &connected)) }).await
    }

    #[tool(description = "Connect to a Director (if needed) and return its name, OS version and access mode.",
        annotations(read_only_hint = true))]
    async fn director_info(&self, Parameters(a): Parameters<DirectorArg>) -> Result<CallToolResult, McpError> {
        self.run("director_info", a.director.clone().unwrap_or_default(), actions::director_info(&self.app, a)).await
    }

    #[tool(description = "Rooms with their devices (ids, names, driver files), agents, and project counts. Start here.",
        annotations(read_only_hint = true))]
    async fn project_overview(&self, Parameters(a): Parameters<DirectorArg>) -> Result<CallToolResult, McpError> {
        self.run("project_overview", String::new(), actions::overview(&self.app, a)).await
    }

    #[tool(description = "Find items by name, driver file name or room name.", annotations(read_only_hint = true))]
    async fn find_items(&self, Parameters(a): Parameters<FindArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("“{}”", a.query);
        self.run("find_items", s, actions::find_items(&self.app, a)).await
    }

    #[tool(description = "Everything about one item: driver/manufacturer/model, properties with their types and options, \
        actions, every connection and what it is connected to, network identity, variables, events with programming, proxies.",
        annotations(read_only_hint = true))]
    async fn get_item(&self, Parameters(a): Parameters<ItemArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("#{}", a.id);
        self.run("get_item", s, actions::get_item(&self.app, a)).await
    }

    #[tool(description = "Connection (binding) definitions across the project with what each is connected to. \
        Filter by device, class (HDMI, IR_OUT, STEREO…) or only unconnected ones.", annotations(read_only_hint = true))]
    async fn list_connections(&self, Parameters(a): Parameters<ConnectionsArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("{:?} {:?}", a.device, a.class);
        self.run("list_connections", s, actions::connections(&self.app, a)).await
    }

    #[tool(description = "Programming: each event and the lines of code under it, optionally for one device or agent.",
        annotations(read_only_hint = true))]
    async fn get_programming(&self, Parameters(a): Parameters<ProgrammingArgs>) -> Result<CallToolResult, McpError> {
        self.run("get_programming", format!("{:?}", a.device), actions::programming(&self.app, a)).await
    }

    #[tool(description = "Variables programming can test and set (If/While conditions, add_variable_command): \
        each with its owner device, type (String, Number, Float, Boolean…), whether it's read-only, and its value.",
        annotations(read_only_hint = true))]
    async fn get_variables(&self, Parameters(a): Parameters<VariablesArgs>) -> Result<CallToolResult, McpError> {
        self.run("get_variables", format!("{:?}", a.device), actions::variables(&self.app, a)).await
    }

    #[tool(description = "Network identities (SDDP/IP/Zigbee bindings) in the project and every device Director has \
        discovered, including discovered devices not yet in the project.", annotations(read_only_hint = true))]
    async fn network_status(&self, Parameters(a): Parameters<DirectorArg>) -> Result<CallToolResult, McpError> {
        self.run("network_status", String::new(), actions::network(&self.app, a)).await
    }

    #[tool(description = "Listen for SDDP announcements on this computer's network: device type, IP, manufacturer, \
        model and the driver file each device names.", annotations(read_only_hint = true))]
    async fn discover_sddp(&self, Parameters(a): Parameters<SddpArgs>) -> Result<CallToolResult, McpError> {
        self.run("discover_sddp", String::new(), actions::discover_sddp(a)).await
    }

    #[tool(description = "Detect a Composer Pro remote-support session on this computer (its 10.123.x.y relay adapter) \
        and return the local address a controller is reachable at through it. Read-only: inspects this machine's \
        network interfaces and probes the Director port with a plain TCP connect. Add a reported director_addr as a \
        Director to connect through the session as a standard client.", annotations(read_only_hint = true))]
    async fn detect_sidecar(&self) -> Result<CallToolResult, McpError> {
        self.run("detect_sidecar", String::new(), actions::detect_sidecar()).await
    }

    #[tool(description = "Zigbee mesh information from the controller: server, mesh, nodes or zaps. \
        To manage the mesh (permit-join to pair, remove a node, flash an access point) propose a \
        zigbee_control op; to pair a joined device to its driver use add_network_binding type 3.",
        annotations(read_only_hint = true))]
    async fn zigbee(&self, Parameters(a): Parameters<ZigbeeArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("{:?}", a.query);
        self.run("zigbee", s, actions::zigbee(&self.app, a)).await
    }

    #[tool(description = "Search for a driver across Control4's online database (~25k drivers) and the open \
        registry (Open C4 Drivers) at once, by text; or by SDDP search type (Control4 only). Returns `drivers` \
        with each result's `source` (control4 | openc4drivers) and `install_from` token to pass to \
        install_driver/add_driver (`online` for Control4, `registry:<id>` for the registry), plus file names, \
        proxies, and for registry drivers the GitHub `repo_url` and star count. For a registry driver's full \
        details, version history and bundled docs, call registry_driver with its id.", annotations(read_only_hint = true))]
    async fn search_drivers(&self, Parameters(a): Parameters<DriverSearchArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("“{}” {:?}", a.text, a.search_type);
        self.run("search_drivers", s, actions::search_drivers(&self.app, a)).await
    }

    #[tool(description = "Full record of one Open C4 Drivers registry driver, by its id (from a search_drivers \
        result): version history (each with release notes and a download), what it works with and requires, the \
        bundled documentation (HTML/text), and the GitHub repository it comes from. Install it with \
        install_driver/add_driver using from `registry:<id>` (or `registry:<id>@<tag>` for a specific release).",
        annotations(read_only_hint = true))]
    async fn registry_driver(&self, Parameters(a): Parameters<RegistryDriverArgs>) -> Result<CallToolResult, McpError> {
        let s = a.id.clone();
        self.run("registry_driver", s, actions::registry_driver(&self.app, a)).await
    }

    #[tool(description = "Backups (.c4p) in openComposer's library, including restore points taken before each approved change.",
        annotations(read_only_hint = true))]
    async fn list_backups(&self) -> Result<CallToolResult, McpError> {
        self.run("list_backups", String::new(), async { Ok(actions::list_backups(&self.app)) }).await
    }

    #[tool(description = "Save the live project to the backup library as a .c4p (only reads from the Director).",
        annotations(read_only_hint = true))]
    async fn backup_project(&self, Parameters(a): Parameters<DirectorArg>) -> Result<CallToolResult, McpError> {
        self.run("backup_project", String::new(), actions::backup_now(&self.app, a)).await
    }

    #[tool(description = "Semantic diff between two projects: `live`, `live:<director>` or `backup:<file>`.",
        annotations(read_only_hint = true))]
    async fn compare_projects(&self, Parameters(a): Parameters<CompareArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("{} → {}", a.from, a.to);
        self.run("compare_projects", s, actions::compare(&self.app, a)).await
    }

    #[tool(description = "Call any read-only Director method (Get*/Is*) directly, for data the other tools don't cover.",
        annotations(read_only_hint = true))]
    async fn director_read(&self, Parameters(a): Parameters<ReadArgs>) -> Result<CallToolResult, McpError> {
        let s = a.method.clone();
        self.run("director_read", s, actions::director_read(&self.app, a)).await
    }

    #[tool(description = "Change the project. Give an ordered list of ops (add_device, add_room, add_location (site/building/floor), remove_item, rename_item, \
        move_item, add_connection, remove_connection, add_network_binding, remove_network_binding, set_property, run_action, add_code, remove_code, add_conditional, add_else, add_control, add_variable_command, move_code, set_code_enabled, \
        add_schedule_entry, modify_schedule_entry, remove_schedule_entry, and for other built-in agents (ids and current settings from agent_view): \
        add_lighting_scene, rename_lighting_scene, remove_lighting_scene, set_scene_light, remove_scene_light, add_announcement, modify_announcement, \
        remove_announcement, add_wake_sleep_room, modify_wake_sleep_room, remove_wake_sleep_room, add/modify/remove_push_notification, \
        add/modify/remove_email_template, keypad_button {keypad (the keypad's proxy), change: {action: add, button (top slot, 0 = top), name, slots 1-3, led_behavior?, on_color?, off_color?} | \
        {action: set, button, name?, engraving?, led_behavior?, on_color?, off_color?} | {action: remove, button}} (Composer's keypad buttons; \
        led_behavior follow_connection | push_release | programmed; read them first with keypad_buttons; to re-lay out a keypad, remove its buttons and add the new ones \
        in one change; wire a new button's connection in a later change), remove_driver_file {filename} (deletes a .c4z no device uses from the controller; controller_drivers lists them), and zigbee_control {iddevice (the controller's Zigbee server, = director_info device_id), action: {zigbee: permit_join, seconds} | {zigbee: remove_node, address} | {zigbee: identify_access_point, address} | {zigbee: enable_zap, coordinator, idowner?} | {zigbee: disable_zap} (enable/disable a device as a Zigbee access point — for these, iddevice is the AP's OWN device id, NOT the Director; sends ENABLE_ZAP/DISABLE_ZAP, the Director dials the device's project Target IP)}). \
        For add_code take the event id from the device's events and the command from the target's commands (both in get_item). \
        Programming: lines go at `before` (a line id, 0 = the end) under `parent` (an If/While/Else id, 0 = top level). add_conditional adds an If (`loop`: true for a While) \
        testing a device conditional (`{type: device, target, name, logic, params}` from the target's `conditionals` in get_item) or a variable \
        (`{type: variable, variable: {device, id}, logic, value | other}` from get_variables); add_else puts an Else right after an If (parent = the If's parent, before = the line after it); \
        add_control adds `{type: delay, ms}`, stop, break or `{type: comment, text}`; lines inside a new If go in a later change, once it has an id (get_programming). \
        To change a line, add_code the new one with parent = the old line's parent and before = the old line's id, then remove_code \
        the old one, in one change (Composer does the same: there is no in-place edit, and the new line gets a new id); add \
        set_code_enabled false if the old line was disabled. The user sees a \
        project diff and approves or declines; this call waits for that and returns what happened, including new item ids.",
        annotations(read_only_hint = false, destructive_hint = true))]
    async fn propose_changes(&self, Parameters(a): Parameters<ProposeArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("{} change(s)", a.ops.len());
        self.run("propose_changes", s, actions::propose(&self.app, a, self.source)).await
    }

    #[tool(description = "Whether a driver file (e.g. roku.c4z) is on the controller, with its version and details.",
        annotations(read_only_hint = true))]
    async fn driver_status(&self, Parameters(a): Parameters<DriverArgs>) -> Result<CallToolResult, McpError> {
        let s = a.filename.clone();
        self.run("driver_status", s, actions::driver_status(&self.app, a)).await
    }

    #[tool(description = "Put a driver file on the controller so devices can use it. The file comes from \
        `path:<absolute path>`, `backup:<library file>`, `director:<another Director>`, `online` (Control4's \
        driver database, checksum verified, as Composer downloads a driver) or `registry:<id>` (the Open C4 \
        Drivers registry, checksum verified; id from search_drivers). Needs approval.",
        annotations(read_only_hint = false, destructive_hint = false))]
    async fn install_driver(&self, Parameters(a): Parameters<InstallDriverArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("{} from {}", a.filename, a.from);
        self.run("install_driver", s, actions::install_driver(&self.app, a, self.source)).await
    }

    #[tool(description = "Replace a driver that devices already use with a newer file, as Composer's Update Driver does. \
        The controller's Driver Update agent is asked first; if versions are equal or older nothing happens unless force=true. \
        The file comes from `path:<absolute path>`, `backup:<library file>`, `director:<another Director>`, \
        `online` (Control4's driver database, checksum verified) or `registry:<id>` (the Open C4 Drivers \
        registry, checksum verified). Needs approval \
        (a restore point is made). Returns the agent's evaluation and the installed version a few seconds later; with \
        wait_secs it waits through any Director restart until every device running the file (and `also` files) reports \
        the new version, and returns them.",
        annotations(read_only_hint = false, destructive_hint = true))]
    async fn update_driver(&self, Parameters(a): Parameters<UpdateDriverArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("{} from {}", a.filename, a.from);
        self.run("update_driver", s, actions::update_driver(&self.app, a, self.source)).await
    }

    #[tool(description = "A keypad's buttons, top first, as Composer's Assembled Keypad shows them: each button's id \
        (its top slot), name, height in slots, LED behavior, colors and the BUTTON_LINK connection other drivers' \
        button links wire to. `keypad` is the keypad's proxy (get_item on the keypad → children). Change buttons \
        with propose_changes op keypad_button.", annotations(read_only_hint = true))]
    async fn keypad_buttons(&self, Parameters(a): Parameters<actions::KeypadButtonsArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("#{}", a.keypad);
        self.run("keypad_buttons", s, actions::keypad_buttons(&self.app, a)).await
    }

    #[tool(description = "What a driver printed (the Lua output Composer shows) for a device id: lines buffered since \
        openComposer connected (up to 500 per device). Answers at once; pass `seconds` (max 60) to also wait for new \
        lines, which come back with new=true. Optional `contains` filter (any case). Most drivers only print with \
        their Debug Mode property on.", annotations(read_only_hint = true))]
    async fn lua_output(&self, Parameters(a): Parameters<LuaOutputArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("#{}", a.iddevice);
        self.run("lua_output", s, actions::lua_output(&self.app, a)).await
    }

    #[tool(description = "Variable changes in the order Director reported them, for devices you name (device, \
        proxy or room ids; empty = every device, without names): what is buffered since openComposer connected (up \
        to 500 per device) plus what arrives within `seconds` (max 60), marked new=true. To see what a command \
        changed, read once for `last_seq`, send the command, then read with `after` set to it. Optional `variable` \
        filters by name (any case). For current values use get_variables.", annotations(read_only_hint = true))]
    async fn watch_variables(&self, Parameters(a): Parameters<WatchVariablesArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("{:?}", a.devices);
        self.run("watch_variables", s, actions::watch_variables(&self.app, a)).await
    }

    #[tool(description = "Driver files installed on the controller (manufacturer, model, version, SDDP search types).",
        annotations(read_only_hint = true))]
    async fn controller_drivers(&self, Parameters(a): Parameters<DirectorArg>) -> Result<CallToolResult, McpError> {
        self.run("controller_drivers", String::new(), actions::controller_drivers(&self.app, a)).await
    }

    #[tool(description = "Download a controller snapshot: a zip of its logs (director.log, driver_debug.log, broker.log and their \
        rotated copies), the file Composer's Tools > Device Logs > Download saves. Logs in RAM are lost on a reboot, so take it first. \
        The controller builds it on request (about 15-20 s). Saved under logs/ in openComposer's data folder; returns the path.",
        annotations(read_only_hint = true))]
    async fn download_logs(&self, Parameters(mut a): Parameters<DownloadLogsArgs>) -> Result<CallToolResult, McpError> {
        a.path = None; // MCP clients get logs/ in the data folder; only the app's Save dialog picks a path.
        self.run("download_logs", String::new(), actions::download_logs(&self.app, a)).await
    }

    #[tool(description = "The system's controllers and touch screens with their OS versions and update state, the \
        controller OS releases Control4's update catalogs offer, and which devices each would update. Read-only.",
        annotations(read_only_hint = true))]
    async fn os_updates(&self, Parameters(a): Parameters<OsUpdatesArgs>) -> Result<CallToolResult, McpError> {
        let s = a.release.clone().unwrap_or_default();
        self.run("os_updates", s, actions::os_updates(&self.app, a)).await
    }

    #[tool(description = "Install a controller OS release from os_updates' `available` on every device not already on \
        it, as Composer's Update Manager does. Needs approval; the devices download it, update and restart, and \
        can't be taken back to the old version from here. Returns once the agent accepts or refuses it.",
        annotations(read_only_hint = false, destructive_hint = true))]
    async fn start_os_update(&self, Parameters(a): Parameters<StartOsUpdateArgs>) -> Result<CallToolResult, McpError> {
        let s = a.release.clone();
        self.run("start_os_update", s, actions::start_os_update(&self.app, a, self.source)).await
    }

    #[tool(description = "Driver files in openComposer's library (imported, from backups, or Composer's folders on this PC).",
        annotations(read_only_hint = true))]
    async fn library_drivers(&self) -> Result<CallToolResult, McpError> {
        self.run("library_drivers", String::new(), async { Ok(actions::library_drivers(&self.app)) }).await
    }

    #[tool(description = "Copy a .c4z/.c4i from this computer into openComposer's driver library.",
        annotations(read_only_hint = false, destructive_hint = false))]
    async fn import_driver(&self, Parameters(a): Parameters<ImportDriverArgs>) -> Result<CallToolResult, McpError> {
        let s = a.path.clone();
        self.run("import_driver", s, async { actions::import_driver(&self.app, a) }).await
    }

    #[tool(description = "Add a device to a room from a driver file, installing the file first when the controller \
        doesn't have it (from the library, another Director or Control4's driver database, checksum verified, as \
        Composer does) and optionally identifying it on the network — one approval. Use this rather than \
        propose_changes when adding drivers.",
        annotations(read_only_hint = false, destructive_hint = false))]
    async fn add_driver(&self, Parameters(a): Parameters<AddDriverArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("{} → #{}", a.filename, a.room);
        self.run("add_driver", s, actions::add_driver(&self.app, a, self.source)).await
    }

    #[tool(description = "What the openComposer window is showing right now: view, selected item (id, name, path), \
        inspector tab. Use it to resolve \"this\", \"here\", \"the selected device\".", annotations(read_only_hint = true))]
    async fn ui_context(&self) -> Result<CallToolResult, McpError> {
        self.run("ui_context", String::new(), async { Ok(actions::ui_context(&self.app)) }).await
    }

    #[tool(description = "Steer the openComposer window: switch view, select an item in the project tree, pick the \
        inspector tab, or open the approvals drawer. Use it to show the user what you're talking about.",
        annotations(read_only_hint = false, destructive_hint = false))]
    async fn ui_show(&self, Parameters(a): Parameters<UiShowArgs>) -> Result<CallToolResult, McpError> {
        self.run("ui_show", format!("{:?} {:?} {:?}", a.view, a.item, a.tab), async { actions::ui_show(&self.app, a) }).await
    }

    #[tool(description = "What Composer's own editor shows for a built-in agent: Scheduler events \
        (time, repeat, next run, the programming under each), Advanced Lighting scenes with their lights' steps, \
        announcements, Wake/Sleep room defaults, push/email notifications, plus the choices an editor offers \
        (lights, rooms, screens, media sources, snapshot providers). Entries carry a `spec` to start a change from. \
        Change them with propose_changes: *_schedule_entry, *_lighting_scene, set/remove_scene_light, *_announcement, \
        *_wake_sleep_room, *_push_notification, *_email_template.",
        annotations(read_only_hint = true))]
    async fn agent_view(&self, Parameters(a): Parameters<ItemArgs>) -> Result<CallToolResult, McpError> {
        self.run("agent_view", format!("#{}", a.id), actions::agent_view(&self.app, a)).await
    }

    #[tool(description = "A device's variables right now (power, level, input…): its live state.",
        annotations(read_only_hint = true))]
    async fn device_state(&self, Parameters(a): Parameters<StateArgs>) -> Result<CallToolResult, McpError> {
        self.run("device_state", format!("#{}", a.device), actions::device_state(&self.app, a)).await
    }

    #[tool(description = "Drive a driver's own UI page (its setup or web tab) the way the page does: send the \
        command the page sends, then return what the driver pushed back to its UI (replies and progress, JSON \
        params parsed) once `reply` arrives or the wait ends. For a page that sends base64 JSON, give the request \
        as `data` and read the matching answer from `reply`. Like send_command it runs at once, so send only what \
        the user asked for; a read-only Director refuses it.",
        annotations(read_only_hint = false, destructive_hint = true))]
    async fn ui_request(&self, Parameters(a): Parameters<actions::UiRequestArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("{} → #{}", a.command, a.device);
        self.run("ui_request", s, actions::ui_request(&self.app, a)).await
    }

    #[tool(description = "Every device running the given driver files (all .c4z devices when empty): name, room, \
        driver file, the version Director reports, and the property values you name (e.g. Driver Status). Reads \
        the project fresh, so it shows an update's result.",
        annotations(read_only_hint = true))]
    async fn driver_instances(&self, Parameters(a): Parameters<actions::InstancesArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("{} file(s)", a.filenames.len());
        self.run("driver_instances", s, actions::driver_instances(&self.app, a)).await
    }

    #[tool(description = "Set a driver property to a secret (a token, a password) read from a private file \
        (absolute path, mode 0600, optionally one JSON string field), so the value is never typed into a call or \
        shown in a reply. Approved like set_property.",
        annotations(read_only_hint = false, destructive_hint = true))]
    async fn set_property_from_file(&self, Parameters(a): Parameters<actions::PropertyFromFileArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("{} on #{}", a.name, a.device);
        self.run("set_property_from_file", s, actions::set_property_from_file(&self.app, a, self.source)).await
    }

    #[tool(description = "Read a device/room/proxy with a GET_*/IS_* command and get its reply — how Composer \
        browses a room's audio media (GET_AUDIO_MEDIA, to find and play a station into a room) or reads live \
        settings (GET_VOLUME_LEVEL, IS_MUTED). Read-only, no approval. Non-read commands go through send_command.",
        annotations(read_only_hint = true))]
    async fn device_read(&self, Parameters(a): Parameters<DeviceReadArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("{} → #{}", a.command, a.device);
        self.run("device_read", s, actions::device_read(&self.app, a)).await
    }

    #[tool(description = "The History agent's records, newest first — what Composer's History Agent › History Data and \
        the app's History list show (lock and door changes with who did them, sign-ins, driver updates). Filter by \
        device, category or start time. Read-only.",
        annotations(read_only_hint = true))]
    async fn history(&self, Parameters(a): Parameters<actions::HistoryArgs>) -> Result<CallToolResult, McpError> {
        let s = a.device.map(|d| format!("#{d}")).unwrap_or_else(|| "all".into());
        self.run("history", s, actions::history(&self.app, a)).await
    }

    #[tool(description = "What a room can play: its Watch/Listen source lists from the controller (the same lists Control4's \
        navigator and real Composer show). Audio sources like TuneIn are under listen_devices. Pass the room id.",
        annotations(read_only_hint = true))]
    async fn media_sources(&self, Parameters(a): Parameters<MediaArgs>) -> Result<CallToolResult, McpError> {
        self.run("media_sources", format!("room #{}", a.room), actions::media_sources(&self.app, a)).await
    }

    #[tool(description = "Saved favorites on the controller — a user's pinned stations and menus (e.g. TuneIn favorites). \
        Each favorite's path is a menu or a /rooms/:r/items/:i pin.", annotations(read_only_hint = true))]
    async fn favorites(&self, Parameters(a): Parameters<DirectorArg>) -> Result<CallToolResult, McpError> {
        self.run("favorites", String::new(), actions::favorites(&self.app, a)).await
    }

    #[tool(description = "A room's live now-playing and selected-source state from the controller's REST variable bus. \
        Pass the room id.", annotations(read_only_hint = true))]
    async fn now_playing(&self, Parameters(a): Parameters<MediaArgs>) -> Result<CallToolResult, McpError> {
        self.run("now_playing", format!("room #{}", a.room), actions::now_playing(&self.app, a)).await
    }

    #[tool(description = "Send a command to a device now (e.g. ON, SET_LEVEL with LEVEL=50, SET_VOLUME_LEVEL, \
        SELECT_AUDIO_DEVICE, MUTE_TOGGLE). It runs at once, without an approval card, and acts on real equipment: \
        send only what the user asked for. Refused when the Director is read-only. Commands \
        come from get_item → commands. A built-in proxy's commands (ON, SET_LEVEL_TARGET…) go to the proxy's id; \
        a DriverWorks driver's own go to its device under the name get_item shows there (e.g. `Turn On`, or \
        `Set Option` with an `Option` param). A built-in proxy lists its commands there without their params \
        (light_v2) or not at all (thermostatV2), nor the settings Composer's property pages send, which are \
        commands too. \
        Verified live: ON and OFF (light_v2, fan), LOCK and UNLOCK (lock), PLAY and PAUSE (media_service) take \
        no params; light_v2 SET_BRIGHTNESS_RATE_DEFAULT (LIGHT_BRIGHTNESS_RATE_DEFAULT in ms, \
        Composer's Default Brightness and Color Rate); thermostatV2 SET_SETPOINT_HEAT and SET_SETPOINT_SINGLE \
        (CELSIUS or FAHRENHEIT), SET_SETPOINT_DEHUMIDIFY (SETPOINT); blind SET_LEVEL_TARGET (LEVEL_TARGET, \
        0–100; SET_LEVEL doesn't move a blind); security PARTITION_ARM (ArmType, UserCode, InterfaceID) and \
        PARTITION_DISARM (UserCode, InterfaceID); ARM_AWAY and the like are ignored. For any other, make the \
        change once in Composer: director.log in a log snapshot (download_logs) shows each command Composer sent \
        to the device, with its params when the log is detailed enough. Returns what the driver answered, if \
        anything (as JSON when it is XML). \
        For GET_*/IS_* reads (media browse, current state) use device_read instead. With watch_seconds it then \
        watches watch_devices (default the device) and returns a `timeline` of the variable changes and Lua output \
        that followed, each with `ms` after sending, to see what a command set off and in what order. \
        To run Lua in a driver, as Composer's Lua tab does, send LUA_COMMANDS to its device with the code \
        in a COMMANDS param; set watch_seconds to get what it prints.",
        annotations(read_only_hint = false, destructive_hint = true))]
    async fn send_command(&self, Parameters(a): Parameters<CommandArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("{} → #{}", a.command, a.device);
        self.run("send_command", s, actions::send_command(&self.app, a, self.source)).await
    }

    #[tool(description = "Replace the Director's whole project with a backup from the library (Composer's Load Project). \
        Needs approval; a restore point of the current project is saved first.",
        annotations(read_only_hint = false, destructive_hint = true))]
    async fn load_backup(&self, Parameters(a): Parameters<LoadBackupArgs>) -> Result<CallToolResult, McpError> {
        let s = a.backup.clone();
        self.run("load_backup", s, actions::load_backup(&self.app, a, self.source)).await
    }

    #[tool(description = "Undo a change that was applied (by approval_id from its result): proposes the changes that \
        take the project back, which the user approves like any change. Removed items and programming lines, \
        commands and driver installs can't be undone this way; the result says what wasn't put back \
        (load_backup with the change's restore_point covers those).",
        annotations(read_only_hint = false, destructive_hint = true))]
    async fn undo_change(&self, Parameters(a): Parameters<UndoArgs>) -> Result<CallToolResult, McpError> {
        let s = a.approval_id.clone();
        self.run("undo_change", s, actions::undo_change(&self.app, a, self.source)).await
    }

    #[tool(description = "Export Advanced Lighting scenes (all, or those named) as a file: each scene's lights by room \
        and name with their steps, so import_scenes can bring them into this or another project.",
        annotations(read_only_hint = true))]
    async fn export_scenes(&self, Parameters(mut a): Parameters<ExportScenesArgs>) -> Result<CallToolResult, McpError> {
        a.path = None; // MCP clients get the file back; only the app's Save dialog writes to disk.
        let s = format!("{} scene(s)", a.scenes.len());
        self.run("export_scenes", s, actions::export_scenes(&self.app, a)).await
    }

    #[tool(description = "Import Advanced Lighting scenes from a file export_scenes made (from this or another \
        project), as one approval: scenes that don't exist are added, ones that do (by name) get the file's \
        lights. Lights are matched by room and name; the result lists any that weren't found.",
        annotations(read_only_hint = false, destructive_hint = false))]
    async fn import_scenes(&self, Parameters(mut a): Parameters<ImportScenesArgs>) -> Result<CallToolResult, McpError> {
        a.path = None; // the file comes in the call; only the app's Open dialog reads from disk.
        let s = a.file.as_ref().map(|f| format!("{} scene(s)", f.scenes.len())).unwrap_or_default();
        self.run("import_scenes", s, actions::import_scenes(&self.app, a, self.source)).await
    }

    #[tool(description = "Plan replacing one device with another that runs a different driver (an IR .c4i \
        with an IP .c4z, one maker's driver with another's): how each wired connection maps across, by \
        meaning rather than id, with a confidence and reason; settings that carry; the names; programming \
        lines that name the old device (not moved). Add the new device to the same room first (add_driver). \
        Read-only; apply_driver_swap proposes it.",
        annotations(read_only_hint = true))]
    async fn plan_driver_swap(&self, Parameters(a): Parameters<DriverSwapArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("{} -> {}", a.old, a.new);
        self.run("plan_driver_swap", s, actions::plan_driver_swap(&self.app, a)).await
    }

    #[tool(description = "Propose a driver swap as one approval: unwire the old device, wire the new one the \
        way plan_driver_swap mapped it (with any overrides), carry matching settings, give the new device \
        the old one's name and rename the old one \"(old)\". The old device stays in the project.",
        annotations(read_only_hint = false, destructive_hint = false))]
    async fn apply_driver_swap(&self, Parameters(a): Parameters<DriverSwapArgs>) -> Result<CallToolResult, McpError> {
        let s = format!("{} -> {}", a.old, a.new);
        self.run("apply_driver_swap", s, actions::apply_driver_swap(&self.app, a, self.source)).await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for OpenComposerMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("openComposer", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }
}

async fn require_token(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    let expected = app.config.read().unwrap().mcp.token.clone();
    let header = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string);
    let query = req.uri().query().and_then(|q| {
        q.split('&').find_map(|kv| kv.strip_prefix("token=")).map(str::to_string)
    });
    let given = header.or(query).unwrap_or_default();
    // The fixed token (stdio bridge, in-app agent, header-configured clients) or one issued
    // through sign-in.
    if constant_time_eq(given.as_bytes(), expected.as_bytes()) || (!given.is_empty() && crate::oauth::valid(&app, &given)) {
        return next.run(req).await;
    }
    // Tell MCP clients where to sign in (they then open the browser to /authorize).
    let challenge = crate::oauth::challenge(req.headers());
    (StatusCode::UNAUTHORIZED, [(axum::http::header::WWW_AUTHENTICATE, challenge)]).into_response()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct McpStatus {
    pub listening: bool,
    pub url: String,
    pub lan: bool,
    pub error: Option<String>,
    /// The port actually bound — the configured one, or a fallback when it was taken (the
    /// in-app agent always uses this).
    pub port: u16,
}

static RUNNING: OnceLock<Mutex<Option<tokio::task::AbortHandle>>> = OnceLock::new();
static STATUS: OnceLock<Mutex<McpStatus>> = OnceLock::new();

pub fn status() -> McpStatus {
    STATUS
        .get_or_init(|| Mutex::new(McpStatus { listening: false, url: String::new(), lan: false, error: None, port: 0 }))
        .lock()
        .unwrap()
        .clone()
}

fn set_status(app: &App, s: McpStatus) {
    *STATUS.get_or_init(|| Mutex::new(s.clone())).lock().unwrap() = s.clone();
    app.emit("mcp", &s);
}

/// (Re)start the server with the current settings.
pub async fn restart(app: Arc<App>) {
    let _ = restart_with(app, None).await;
}

pub(crate) async fn restart_fixed(
    app: Arc<App>,
    shutdown: tokio::sync::oneshot::Receiver<()>,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    restart_with(app, Some(shutdown)).await
}

async fn restart_with(
    app: Arc<App>,
    headless_shutdown: Option<tokio::sync::oneshot::Receiver<()>>,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    if let Some(h) = RUNNING.get_or_init(Default::default).lock().unwrap().take() {
        h.abort();
    }
    let cfg = app.config().mcp;
    let ip = if cfg.lan { [0, 0, 0, 0] } else { [127, 0, 0, 1] };
    let addr = SocketAddr::from((ip, cfg.port));
    let url = format!("http://{}:{}/mcp", if cfg.lan { lan_ip().unwrap_or_else(|| "127.0.0.1".into()) } else { "127.0.0.1".into() }, cfg.port);
    // If the port is taken (another openComposer, a test server…), still serve the in-app
    // agent on a free loopback port, and say so: external clients need the configured one.
    let (listener, fallback) = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => (l, None),
        Err(e) if headless_shutdown.is_some() => {
            if e.kind() == std::io::ErrorKind::AddrInUse {
                anyhow::bail!("port {} in use, is the GUI running?", cfg.port);
            }
            anyhow::bail!("can't listen on {addr}: {e}");
        }
        Err(e) => match tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await {
            Ok(l) => (l, Some(format!("port {} is in use ({e}); external MCP clients can't connect until it's free", cfg.port))),
            Err(e2) => {
                set_status(&app, McpStatus { listening: false, url, lan: cfg.lan, error: Some(format!("can't listen on {addr}: {e}; no fallback either: {e2}")), port: 0 });
                return Err(e2.into());
            }
        },
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(cfg.port);
    let service = |source: &'static str| {
        let app = app.clone();
        StreamableHttpService::new(
            move || Ok(OpenComposerMcp::new(app.clone(), source)),
            LocalSessionManager::default().into(),
            {
                let mut c = StreamableHttpServerConfig::default();
                c.legacy_session_mode = false;
                c.json_response = true;
                // The token is the gate; LAN clients reach us by IP or hostname.
                c.allowed_hosts = vec![];
                c
            },
        )
    };
    let router = axum::Router::new()
        .nest_service("/mcp", service("MCP client"))
        .nest_service("/agent/mcp", service("In-app agent"))
        .layer(middleware::from_fn_with_state(app.clone(), require_token))
        // Driver web tabs: guarded by a per-launch key in the path, not the bearer token.
        .merge(crate::webui::router(app.clone()))
        // Sign-in for MCP clients; approval happens in the app window.
        .merge(crate::oauth::router(app.clone()));
    set_status(&app, McpStatus { listening: true, url, lan: cfg.lan, error: fallback, port });
    let task = tokio::spawn(async move {
        let server = axum::serve(listener, router);
        let result = match headless_shutdown {
            Some(signal) => server.with_graceful_shutdown(async move { let _ = signal.await; }).await,
            None => server.await,
        };
        if let Err(e) = result {
            tracing::error!("MCP server stopped: {e}");
        }
    });
    *RUNNING.get_or_init(Default::default).lock().unwrap() = Some(task.abort_handle());
    Ok(task)
}

/// This machine's LAN address, for the URL shown to other machines.
pub fn lan_ip() -> Option<String> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    Some(s.local_addr().ok()?.ip().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Paths};

    #[tokio::test]
    async fn headless_rejects_an_occupied_configured_port() -> anyhow::Result<()> {
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = occupied.local_addr()?.port();
        let paths = Paths { data: std::env::temp_dir().join(format!("oc-mcp-{}", uuid::Uuid::new_v4())) };
        std::fs::create_dir(&paths.data)?;
        let mut cfg = Config::default();
        cfg.mcp.port = port;
        cfg.mcp.lan = false;
        cfg.save(&paths.config())?;
        let app = App::new_headless(paths.clone());
        let (_stop, stopped) = tokio::sync::oneshot::channel();

        let result = restart_fixed(app, stopped).await;
        std::fs::remove_file(paths.config())?;
        std::fs::remove_dir(paths.data)?;
        assert_eq!(result.unwrap_err().to_string(), format!("port {port} in use, is the GUI running?"));
        Ok(())
    }
}
