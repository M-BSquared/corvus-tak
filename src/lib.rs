//! TAK: the contacts and markers of ATAK, CivTAK, WinTAK and a TAK server on the
//! Home map, and the aircraft on theirs.
//!
//! The network side is the core's `tak` module (Cursor on Target over UDP
//! multicast, UDP, TCP and TLS, with the routes and the MCP tools under
//! `/api/tak`). This plugin follows its `tak` topic, draws what it hears as
//! markers (the TAK colours for friend, hostile, neutral and unknown), lists the
//! contacts, and lets the operator place a marker, write chat and set up the
//! connections. An AI client can also steer the map layer through the tools in
//! [`mcp`], when the operator allows it in the plugin's gear.

mod mcp;
pub mod model;
mod view;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use self::model::{
    markers_for_entities, plan_entities, Applied, Filter, Mirror, ENTITIES_PLUGIN, ENTITIES_TOPIC, ENTITY_RESEND_S,
    ENTITY_UID_PREFIX,
};
// Under other names: the key check of the program reads the language files of the
// application for every literal handed to `translate(`, and a plugin keeps its own.
use corvus_api::i18n::{tr as translate, tr_fmt as translate_fmt};
use corvus_api::net::stream::Stream;
use corvus_api::plugin::options::OptionSpec;
use corvus_api::plugin::shapes::{hex, Style, DEFAULT_COLOR};
use corvus_api::plugin::{Host, Info, MapEvent, McpTool, Plugin, Reply};

pub const MCP_OPTION: &str = "ai";
const KEY_PREFIX: &str = "c:";
const LINE_PREFIX: &str = "l:";
const GEO_PREFIX: &str = "g:";
/// The key of the line or ring through the points of what is not sent yet.
const PREVIEW_KEY: &str = "draw-preview";

/// The switches of the plugin's gear.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Opts {
    pub labels: bool,
    pub stale: bool,
    pub entities: bool,
}

impl Default for Opts {
    fn default() -> Opts {
        Opts {
            labels: true,
            stale: false,
            entities: false,
        }
    }
}

/// A connection being added or changed.
#[derive(Debug, Clone, Default)]
pub struct Editor {
    /// The id of the connection being changed; `None` for a new one.
    pub id: Option<String>,
    pub name: String,
    pub kind: String,
    pub host: String,
    pub port: String,
    pub send: bool,
    pub ca_file: String,
    pub cert_file: String,
    pub key_file: String,
    pub error: String,
}

/// What the operator is placing on the map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaceMode {
    Marker,
    Route,
    Circle,
    Drawing,
}

/// What the operator has typed and not sent yet.
#[derive(Debug, Clone)]
pub struct Form {
    pub mode: PlaceMode,
    pub marker_affiliation: String,
    pub marker_symbol: String,
    pub marker_name: String,
    pub marker_remarks: String,
    /// The radius of a circle, as typed.
    pub radius: String,
    /// The kind of a drawing: "polygon" or "rectangle".
    pub shape_kind: String,
    /// A pick is waited on: the next map click places, or adds a point.
    pub placing: bool,
    /// The points of the route or drawing being drawn, `(lat, lon)`.
    pub points: Vec<(f64, f64)>,
    preview_pts: usize,
    /// What was drawn is on its way out; it clears when the answer says so.
    pub sending: bool,
    /// The operator was told the collection is full; until it has room again.
    pub told_full: bool,
    pub chat: String,
    /// The callsign being typed; `None` while the saved one is shown.
    pub callsign: Option<String>,
}

impl Default for Form {
    fn default() -> Form {
        Form {
            mode: PlaceMode::Marker,
            marker_affiliation: "point".into(),
            marker_symbol: model::PLACE_SYMBOLS[0].0.into(),
            marker_name: String::new(),
            marker_remarks: String::new(),
            radius: "500".into(),
            shape_kind: model::SHAPE_KINDS[0].0.into(),
            placing: false,
            points: Vec::new(),
            preview_pts: 0,
            sending: false,
            told_full: false,
            chat: String::new(),
            callsign: None,
        }
    }
}

enum Job {
    Contacts(Reply),
    Status(Reply),
    /// A change the operator or an AI client asked for: what it was, and the answer.
    Act(&'static str, Reply),
    /// A Map Entities marker sent or taken back: what it was, the uid, the body sent (as text) and the answer.
    Share(ShareOp, String, String, Reply),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ShareOp {
    Send,
    Delete,
}

/// What the plugin did for Map Entities: the markers on the network, by uid.
#[derive(Default)]
struct Share {
    /// The markers the network was told of, with the body sent.
    pushed: HashMap<String, String>,
    /// What the network should show.
    wanted: BTreeMap<String, Value>,
    /// Whether sharing was on, and the revision of the entities, at the last look.
    seen: (bool, u64),
    /// Connections up at the last look; a new one gets everything again.
    links: usize,
    queue: VecDeque<(ShareOp, String)>,
    dirty: bool,
    force: bool,
    resend_at: f64,
    retry_at: f64,
    failing: bool,
}

const SHARE_IN_FLIGHT: usize = 6;
const SHARE_RETRY_S: f64 = 15.0;

#[derive(Default)]
pub struct Tak {
    pub mirror: Mirror,
    pub filter: Filter,
    pub opts: Opts,
    pub selected: Option<String>,
    pub form: Form,
    pub editor: Option<Editor>,
    pub aircraft: Option<(f64, f64)>,
    stream: Option<Stream>,
    inbox: Arc<Mutex<Vec<Value>>>,
    jobs: Vec<Job>,
    share: Share,
    /// Contacts handed to Map Entities this session.
    pub handed: HashSet<String>,
    drawn: HashSet<String>,
    dirty: bool,
    started: bool,
    pub open: bool,
    mcp: mcp::State,
}

impl Plugin for Tak {
    fn info(&self) -> Info {
        Info {
            id: "tak",
            name: "TAK",
            icon: "radio-tower",
            description: "ATAK, CivTAK and WinTAK contacts and markers on the Home map, and the aircraft on theirs",
            version: "2.3.0",
            order: 36,
            can_tab: true,
        }
    }

    fn options(&self) -> Vec<OptionSpec> {
        vec![
            OptionSpec::toggle("labels", "Show callsigns on the map", true),
            OptionSpec::toggle("stale", "Show contacts that stopped reporting", false),
            OptionSpec::toggle("entities", "Send Map Entities to TAK", false).hint(
                "Sends the gates, trees and symbols of the Map Entities plugin to the connected TAK clients as markers, and takes them back when you delete them or switch this off. It needs Share with other plugins in the gear of Map Entities. Without Map Entities nothing is sent.",
            ),
            OptionSpec::toggle(MCP_OPTION, "Let an AI client steer the map layer", false)
                .hint("Adds tools to the MCP server that focus a contact and choose what the map shows. It also needs Plugin tools switched on in Settings, Connections, MCP."),
        ]
    }

    fn start(&mut self, h: &mut Host) {
        if self.started {
            return;
        }
        self.started = true;
        self.filter = Filter::from_settings(&h.settings());
        self.read_options(h);
        let inbox = Arc::clone(&self.inbox);
        self.stream = Some(h.events("tak", move |name, data| {
            if name != "error" && data.is_object() {
                if let Ok(mut q) = inbox.lock() {
                    if q.len() < 512 {
                        q.push(data.clone());
                    }
                }
            }
        }));
    }

    fn tick(&mut self, h: &mut Host) {
        self.aircraft = aircraft_of(h.state);
        let events: Vec<Value> = self
            .inbox
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default();
        for e in &events {
            if self.mirror.apply(e) == Applied::Gap {
                self.jobs.push(Job::Contacts(h.get("/api/tak/tracks?limit=1000")));
                self.jobs.push(Job::Status(h.get("/api/tak")));
            }
            self.dirty = true;
        }
        self.poll_jobs(h);
        self.mcp_run(h);
        self.sync_entities(h);
        if self.dirty {
            self.dirty = false;
            self.draw(h);
        }
    }

    fn open(&mut self, _h: &mut Host) {
        self.open = true;
    }

    fn close(&mut self, h: &mut Host) {
        self.open = false;
        self.editor = None;
        self.drop_points(h);
    }

    fn options_changed(&mut self, h: &mut Host) {
        self.read_options(h);
        self.share.dirty = true;
        self.dirty = true;
    }

    fn map_event(&mut self, e: MapEvent, h: &mut Host) {
        match e {
            MapEvent::Click(key) => {
                if let Some(uid) = key.strip_prefix(KEY_PREFIX) {
                    self.select(Some(uid.to_string()));
                }
            }
            MapEvent::Picked(at) => self.place(at, h),
            MapEvent::PickCancelled => self.form.placing = false,
            MapEvent::Delete(key) => {
                if let Some(uid) = key
                    .strip_prefix(KEY_PREFIX)
                    .filter(|u| self.mirror.contacts.contains_key(*u))
                    .map(str::to_string)
                {
                    self.act("delete", "/api/tak/delete", json!({"uid": uid}), h);
                    self.select(None);
                }
            }
            MapEvent::Deselect => self.select(None),
            MapEvent::DoubleClick(_) | MapEvent::Drag(..) | MapEvent::DragEnd(..) => {}
        }
    }

    fn show(&mut self, ui: &mut corvus_api::egui::Ui, area: corvus_api::egui::Rect, h: &mut Host) -> f32 {
        view::show(self, ui, area, h)
    }

    fn mcp_tools(&self, h: &Host) -> Vec<McpTool> {
        mcp::tools_for(h)
    }

    fn mcp_call(&mut self, name: &str, args: &Value, token: u64, h: &mut Host) {
        self.mcp_start(name, args, token, h);
    }

    fn mcp_take(&mut self, token: u64) -> Option<Result<Value, String>> {
        self.mcp_result(token)
    }
}

/// `[lat, lon]` of the aircraft, when it is connected and has a fix.
fn aircraft_of(state: &Value) -> Option<(f64, f64)> {
    if state.get("connected") != Some(&Value::Bool(true)) {
        return None;
    }
    let pos = state.get("position")?.as_array()?;
    let (lon, lat) = (pos.first()?.as_f64()?, pos.get(1)?.as_f64()?);
    (lat.is_finite() && lon.is_finite() && !(lat == 0.0 && lon == 0.0)).then_some((lat, lon))
}

impl Tak {
    fn read_options(&mut self, h: &Host) {
        let on = |k: &str, d: bool| h.options().get(k).and_then(Value::as_bool).unwrap_or(d);
        self.opts = Opts {
            labels: on("labels", true),
            stale: on("stale", false),
            entities: on("entities", false),
        };
    }

    pub fn select(&mut self, uid: Option<String>) {
        self.selected = uid;
        self.dirty = true;
    }

    pub fn redraw(&mut self) {
        self.dirty = true;
    }

    /// Saves what the map shows.
    pub fn save_filter(&mut self, h: &mut Host) {
        let _ = h.save_settings(&json!({"filter": self.filter.to_value()}), false);
        self.dirty = true;
    }

    /// Asks the core for a change; the answer says what to tell the operator.
    pub fn act(&mut self, what: &'static str, path: &str, body: Value, h: &mut Host) {
        self.jobs.push(Job::Act(what, h.post(path, body)));
    }

    fn poll_jobs(&mut self, h: &mut Host) {
        let mut keep = Vec::new();
        for job in std::mem::take(&mut self.jobs) {
            match job {
                Job::Contacts(r) => match r.take() {
                    None => keep.push(Job::Contacts(r)),
                    Some(Ok(v)) => {
                        self.mirror.replace(v.get("contacts").unwrap_or(&Value::Null));
                        self.dirty = true;
                    }
                    Some(Err(_)) => {}
                },
                Job::Status(r) => match r.take() {
                    None => keep.push(Job::Status(r)),
                    Some(Ok(v)) => {
                        if v.is_object() {
                            self.mirror.status = v;
                        }
                    }
                    Some(Err(_)) => {}
                },
                Job::Share(op, uid, body, r) => match r.take() {
                    None => keep.push(Job::Share(op, uid, body, r)),
                    Some(Ok(_)) => {
                        match op {
                            ShareOp::Send => self.share.pushed.insert(uid, body),
                            ShareOp::Delete => self.share.pushed.remove(&uid),
                        };
                        self.share.failing = false;
                    }
                    Some(Err(why)) => self.share_failed(&why, h),
                },
                Job::Act(what, r) => match r.take() {
                    None => keep.push(Job::Act(what, r)),
                    Some(Ok(v)) => {
                        if let Some(s) = v.get("status").filter(|s| s.is_object()) {
                            self.mirror.status = s.clone();
                        }
                        // The route or drawing went out: its points and the preview go.
                        if matches!(what, "route" | "shape") && self.form.sending {
                            self.drop_points(h);
                        }
                        if matches!(what, "marker" | "route" | "circle" | "shape") {
                            let n = v.get("sent_to").and_then(Value::as_u64).unwrap_or(0);
                            let said = match what {
                                "route" => "Route sent to {n} connection(s).",
                                "circle" => "Circle sent to {n} connection(s).",
                                "shape" => "Drawing sent to {n} connection(s).",
                                _ => "Marker sent to {n} connection(s).",
                            };
                            h.notify("info", &translate_fmt(said, &[("n", &n.to_string())]));
                        }
                    }
                    Some(Err(e)) => {
                        // A refused route or drawing keeps its points for another try.
                        if matches!(what, "route" | "shape") {
                            self.form.sending = false;
                        }
                        h.notify("warning", &e);
                    }
                },
            }
        }
        self.jobs = keep;
    }

    // ---- working with Map Entities ----------------------------------------------

    /// The network could not take a marker: try again in a while, and say so once.
    fn share_failed(&mut self, why: &str, h: &mut Host) {
        self.share.queue.clear();
        self.share.dirty = true;
        self.share.retry_at = h.now + SHARE_RETRY_S;
        if !self.share.failing {
            self.share.failing = true;
            h.notify(
                "warning",
                &translate_fmt(
                    "Map Entities could not be sent to TAK: {why} Trying again.",
                    &[("why", why)],
                ),
            );
        }
    }

    /// Keeps the markers on the network in step with what Map Entities shares:
    /// only while the option is on and that plugin runs, and everything it sent is
    /// taken back when either stops. Nothing here is needed for the rest of the plugin.
    fn sync_entities(&mut self, h: &mut Host) {
        let on = self.opts.entities && h.present(ENTITIES_PLUGIN);
        let rev = h.revision(ENTITIES_TOPIC);
        let links = self.mirror.connections_on();
        if (on, rev) != self.share.seen {
            self.share.seen = (on, rev);
            self.share.wanted = if on {
                h.read(ENTITIES_TOPIC).map(markers_for_entities).unwrap_or_default()
            } else {
                BTreeMap::new()
            };
            self.share.dirty = true;
        }
        if links > self.share.links {
            self.share.force = true;
        }
        self.share.links = links;
        if on && h.now >= self.share.resend_at {
            self.share.resend_at = h.now + ENTITY_RESEND_S;
            self.share.force = true;
        }
        if !on && self.share.pushed.is_empty() && self.share.queue.is_empty() {
            self.share.force = false;
            self.share.dirty = false;
            return;
        }
        if links == 0 {
            return;
        }
        if (self.share.dirty || self.share.force) && h.now >= self.share.retry_at && self.share.queue.is_empty() {
            let (send, gone) = plan_entities(&self.share.wanted, &self.share.pushed, self.share.force);
            self.share.dirty = false;
            self.share.force = false;
            self.share.queue.extend(send.into_iter().map(|u| (ShareOp::Send, u)));
            self.share.queue.extend(gone.into_iter().map(|u| (ShareOp::Delete, u)));
        }
        let in_flight = self.jobs.iter().filter(|j| matches!(j, Job::Share(..))).count();
        for _ in in_flight..SHARE_IN_FLIGHT {
            let Some((op, uid)) = self.share.queue.pop_front() else {
                break;
            };
            match op {
                ShareOp::Send => {
                    let Some(body) = self.share.wanted.get(&uid).cloned() else {
                        continue;
                    };
                    let text = body.to_string();
                    let reply = h.post("/api/tak/marker", body);
                    self.jobs.push(Job::Share(op, uid, text, reply));
                }
                ShareOp::Delete => {
                    let reply = h.post("/api/tak/delete", json!({"uid": uid}));
                    self.jobs.push(Job::Share(op, uid, String::new(), reply));
                }
            }
        }
        if !self.share.queue.is_empty() {
            h.ctx.request_repaint();
        }
    }

    /// Hands a contact to Map Entities, which places it as a point of its own.
    /// False when that plugin is not running.
    pub fn hand_to_entities(&mut self, c: &model::Contact, h: &mut Host) -> bool {
        let sent = h.send(ENTITIES_PLUGIN, model::entity_for_contact(c));
        if sent {
            self.handed.insert(c.uid.clone());
        }
        sent
    }

    pub fn busy(&self) -> bool {
        !self.jobs.is_empty()
    }

    // ---- the map ------------------------------------------------------------

    fn draw(&mut self, h: &mut Host) {
        let mut wanted = HashSet::new();
        for c in self.mirror.contacts.values() {
            if !self.filter.shows(c, self.opts.stale) {
                continue;
            }
            if c.uid.starts_with(ENTITY_UID_PREFIX) && h.present(ENTITIES_PLUGIN) {
                continue;
            }
            let key = format!("{KEY_PREFIX}{}", c.uid);
            let mut style = Style::color(hex(&c.color_hex()).unwrap_or(corvus_api::egui::Color32::WHITE));
            if c.stale {
                style = style.opacity(0.45);
            }
            let label = if self.opts.labels { c.callsign.as_str() } else { "" };
            let title = format!("{} ({})", c.callsign, c.kind);
            let selected = self.selected.as_deref() == Some(c.uid.as_str());
            h.map().marker(
                &key,
                [c.lon, c.lat],
                c.icon(),
                label,
                &title,
                style,
                Some(26.0),
                selected,
                false,
                true,
            );
            wanted.insert(key);
            // The geometry of a route or a drawing, next to its marker.
            let lon_lat = |pts: &[(f64, f64)]| -> Vec<[f64; 2]> { pts.iter().map(|(lat, lon)| [*lon, *lat]).collect() };
            let geo = format!("{GEO_PREFIX}{}", c.uid);
            if c.class == "route" && c.points.len() >= 2 {
                let key = format!("{LINE_PREFIX}{}", c.uid);
                h.map().line(&key, &lon_lat(&c.points), style, Some(3.0), false);
                wanted.insert(key);
            } else if c.class == "drawing" {
                if let Some(radius) = c.radius_m {
                    h.map()
                        .circle(&geo, [c.lon, c.lat], radius, style, Some(0.12), Some(3.0));
                    wanted.insert(geo);
                } else if c.points.len() >= 3 {
                    // The ring closes itself; a repeated last corner is folded in.
                    h.map()
                        .polygon(&geo, &lon_lat(&c.points), style, Some(0.12), Some(3.0), false);
                    wanted.insert(geo);
                } else if c.points.len() == 2 {
                    h.map().line(&geo, &lon_lat(&c.points), style, Some(3.0), false);
                    wanted.insert(geo);
                }
            }
        }
        for gone in self.drawn.difference(&wanted) {
            h.map().remove(gone);
        }
        self.drawn = wanted;
    }

    /// Frames these contacts, or all that are drawn.
    pub fn fit(&self, uids: Option<&[String]>, h: &mut Host) -> usize {
        let pts: Vec<[f64; 2]> = self
            .mirror
            .contacts
            .values()
            .filter(|c| match uids {
                Some(list) => list.contains(&c.uid),
                None => self.filter.shows(c, self.opts.stale),
            })
            .map(|c| [c.lon, c.lat])
            .collect();
        let n = pts.len();
        if n > 0 {
            h.fit(pts);
        }
        n
    }

    // ---- placing on the map ---------------------------------------------------

    /// What the pick that is waited on says, for the mode that asked for it.
    pub fn pick_hint(&self) -> &'static str {
        match self.form.mode {
            PlaceMode::Marker => "Click the map to place the marker. Escape or a right click cancels.",
            PlaceMode::Route => {
                "Click the map to add each point of the route. Escape or a right click ends the drawing."
            }
            PlaceMode::Circle => "Click the map to place the circle. Escape or a right click cancels.",
            PlaceMode::Drawing => {
                "Click the map to add each corner of the drawing. Escape or a right click ends the drawing."
            }
        }
    }

    /// Waits for the next map click: one that places (a marker, a circle
    /// centre) or one of many (the points of a route or a drawing).
    pub fn start_placing(&mut self, h: &mut Host) {
        if self.form.placing {
            return;
        }
        self.form.placing = true;
        h.pick_point();
        h.notify("info", &translate(self.pick_hint()));
    }

    pub fn stop_placing(&mut self, h: &mut Host) {
        if self.form.placing {
            self.form.placing = false;
            h.cancel_pick();
        }
    }

    /// Switches what is being placed; a pick in progress ends and the points
    /// collected so far are dropped.
    pub fn set_mode(&mut self, mode: PlaceMode, h: &mut Host) {
        if self.form.mode == mode {
            return;
        }
        self.form.mode = mode;
        self.drop_points(h);
    }

    /// Switches the kind of drawing; the notice about a full collection starts
    /// over.
    pub fn set_shape_kind(&mut self, kind: &str) {
        if self.form.shape_kind != kind {
            self.form.shape_kind = kind.to_string();
            self.form.told_full = false;
        }
    }

    /// Ends the pick, drops the points collected so far and takes the preview
    /// off.
    pub fn drop_points(&mut self, h: &mut Host) {
        self.stop_placing(h);
        self.form.points.clear();
        self.form.told_full = false;
        self.form.sending = false;
        h.map().remove(PREVIEW_KEY);
        for i in 0..self.form.preview_pts {
            h.map().remove(&format!("{PREVIEW_KEY}-pt-{i}"));
        }
        self.form.preview_pts = 0;
    }

    /// The most points the mode at hand collects: a route or a polygon stops
    /// at what the core takes, a rectangle at its four corners.
    fn point_cap(&self) -> usize {
        match self.form.mode {
            PlaceMode::Drawing if self.form.shape_kind == "rectangle" => 4,
            _ => model::ROUTE_MAX,
        }
    }

    /// What the operator is told once the collection is full.
    fn full_hint(&self) -> &'static str {
        match self.form.mode {
            PlaceMode::Drawing if self.form.shape_kind == "rectangle" => "A rectangle has four corners.",
            PlaceMode::Drawing => "A drawing holds at most 100 points.",
            _ => "A route holds at most 100 points.",
        }
    }

    /// The line or ring through the points collected so far, plus a numbered dot
    /// for each vertex from the first click on, until it is sent.
    fn draw_preview(&mut self, h: &mut Host) {
        let pts: Vec<[f64; 2]> = self.form.points.iter().map(|(lat, lon)| [*lon, *lat]).collect();
        let style = Style::color(DEFAULT_COLOR);
        match self.form.mode {
            PlaceMode::Drawing if pts.len() >= 3 => {
                // The ring closes itself; a repeated last corner is folded in.
                h.map().polygon(PREVIEW_KEY, &pts, style, Some(0.12), Some(3.0), true);
            }
            _ if pts.len() >= 2 => {
                h.map().line(PREVIEW_KEY, &pts, style, Some(3.0), true);
            }
            _ => {
                h.map().remove(PREVIEW_KEY);
            }
        }
        for (i, at) in pts.iter().enumerate() {
            h.map().marker(
                &format!("{PREVIEW_KEY}-pt-{i}"),
                *at,
                "",
                &format!("{}", i + 1),
                "",
                style,
                Some(14.0),
                i + 1 == pts.len(),
                false,
                false,
            );
        }
        for i in pts.len()..self.form.preview_pts {
            h.map().remove(&format!("{PREVIEW_KEY}-pt-{i}"));
        }
        self.form.preview_pts = pts.len();
    }

    /// Adds a point to what is being drawn and goes on waiting for the next.
    /// At what the mode collects, the point is left out and the operator is
    /// told once, until the collection has room again.
    fn add_point(&mut self, at: [f64; 2], h: &mut Host) {
        if self.form.points.len() >= self.point_cap() {
            if !self.form.told_full {
                self.form.told_full = true;
                h.notify("warning", &translate(self.full_hint()));
            }
            h.pick_point();
            return;
        }
        self.form.points.push((at[1], at[0]));
        h.pick_point();
        self.draw_preview(h);
    }

    /// Drops the last point of what is being drawn.
    pub fn undo_point(&mut self, h: &mut Host) {
        self.form.points.pop();
        self.form.told_full = false;
        self.draw_preview(h);
    }

    /// Whether the points collected make a thing worth sending.
    pub fn can_send(&self) -> bool {
        match self.form.mode {
            PlaceMode::Drawing if self.form.shape_kind == "rectangle" => self.form.points.len() == 4,
            PlaceMode::Drawing => self.form.points.len() >= 3,
            _ => self.form.points.len() >= 2,
        }
    }

    /// Sends what the points collected make: a route or a point drawing.
    /// Nothing while it is not enough or one is under way; the points stay
    /// until the answer says it went out, so a refusal costs no work.
    pub fn send_points(&mut self, h: &mut Host) {
        if self.form.sending || !self.can_send() {
            return;
        }
        let (what, path, body) = match self.form.mode {
            PlaceMode::Drawing => (
                "shape",
                "/api/tak/shape",
                model::shape_body(
                    &self.form.shape_kind,
                    &self.form.points,
                    &self.form.marker_name,
                    &self.form.marker_remarks,
                ),
            ),
            _ => (
                "route",
                "/api/tak/route",
                model::route_body(&self.form.points, &self.form.marker_name, &self.form.marker_remarks),
            ),
        };
        self.stop_placing(h);
        self.form.sending = true;
        self.act(what, path, body, h);
    }

    /// The radius as typed, in metres, when it is a number greater than 0.
    fn circle_radius(&self) -> Option<f64> {
        self.form
            .radius
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|r| r.is_finite() && *r > 0.0)
    }

    /// The map was clicked while a pick of this plugin was waited on.
    fn place(&mut self, at: [f64; 2], h: &mut Host) {
        if !self.form.placing {
            return;
        }
        match self.form.mode {
            PlaceMode::Route | PlaceMode::Drawing => self.add_point(at, h),
            PlaceMode::Marker => {
                self.form.placing = false;
                let name = self.form.marker_name.trim();
                let body = json!({
                    "lat": at[1], "lon": at[0],
                    "type": model::marker_type(&self.form.marker_affiliation, &self.form.marker_symbol),
                    "callsign": if name.is_empty() { "Marker" } else { name },
                    "remarks": self.form.marker_remarks.trim(),
                });
                self.act("marker", "/api/tak/marker", body, h);
            }
            PlaceMode::Circle => {
                self.form.placing = false;
                match self.circle_radius() {
                    Some(radius) => {
                        let body =
                            model::circle_body(at[1], at[0], radius, &self.form.marker_name, &self.form.marker_remarks);
                        self.act("circle", "/api/tak/circle", body, h);
                    }
                    None => h.notify(
                        "warning",
                        &translate("The radius is a number of metres greater than 0."),
                    ),
                }
            }
        }
    }
}

/// The language files of this plugin, for the translation layer.
pub const LANG: &[(&str, &str)] = &[
    ("de", include_str!("../lang/de.json")),
    ("fr", include_str!("../lang/fr.json")),
    ("dl", include_str!("../lang/dl.json")),
];

/// One instance of the plugin, for the registry.
pub fn plugin() -> Box<dyn Plugin> {
    Box::new(Tak::default())
}

corvus_api::export_plugin!(plugin, LANG);

#[cfg(test)]
mod tests {
    use super::model::{AFFILIATIONS, CLASSES};
    use super::*;

    #[test]
    fn the_manifest_says_what_the_plugin_says_of_itself() {
        let manifest: serde_json::Value = serde_json::from_str(include_str!("../plugin.json")).expect("plugin.json");
        let i = Tak::default().info();
        for (key, want) in [
            ("id", i.id),
            ("name", i.name),
            ("description", i.description),
            ("icon", i.icon),
            ("version", i.version),
        ] {
            assert_eq!(
                manifest[key], want,
                "plugin.json says something else than the plugin for {key}"
            );
        }
        assert_eq!(manifest["order"], i.order);
        assert_eq!(manifest["can_tab"], i.can_tab);
    }

    #[test]
    fn the_aircraft_needs_a_link_and_a_fix() {
        assert_eq!(
            aircraft_of(&json!({"connected": true, "position": [11.6, 48.0]})),
            Some((48.0, 11.6))
        );
        assert_eq!(
            aircraft_of(&json!({"connected": false, "position": [11.6, 48.0]})),
            None
        );
        assert_eq!(aircraft_of(&json!({"connected": true, "position": [0.0, 0.0]})), None);
        assert_eq!(aircraft_of(&json!({"connected": true})), None);
    }

    #[test]
    fn the_filter_names_are_the_cores() {
        assert_eq!(AFFILIATIONS, ["friend", "hostile", "neutral", "unknown"]);
        assert_eq!(CLASSES.len(), 5);
    }

    #[test]
    fn a_new_plugin_shows_callsigns_and_hides_stale_contacts() {
        assert_eq!(Tak::default().opts, Opts::default());
        assert!(Opts::default().labels && !Opts::default().stale);
    }

    // ---- placing --------------------------------------------------------------

    use corvus_api::net::http::Server;
    use corvus_api::plugin::bus::Bus;
    use corvus_api::plugin::shapes::{Kind, ShapeSet};
    use corvus_api::plugin::Outbox;
    use serde_json::Map;
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// A backend that answers every request, keeping what was asked of it:
    /// `sent_to: 2` while it agrees, the service's 409 reason while it refuses.
    struct Backend {
        server: Server,
        seen: Arc<Mutex<Vec<(String, Value)>>>,
        refuse: Arc<AtomicBool>,
    }

    impl Backend {
        fn new() -> Backend {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let server = Server::local(listener.local_addr().unwrap().port());
            let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
            let refuse = Arc::new(AtomicBool::new(false));
            let (log, no) = (Arc::clone(&seen), Arc::clone(&refuse));
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let (log, no) = (Arc::clone(&log), Arc::clone(&no));
                    std::thread::spawn(move || {
                        let mut request = Vec::new();
                        let mut buf = [0u8; 4096];
                        while let Ok(n) = stream.read(&mut buf) {
                            request.extend_from_slice(&buf[..n]);
                            if n == 0 || whole(&request) {
                                break;
                            }
                        }
                        let text = String::from_utf8_lossy(&request).to_string();
                        let line = text
                            .lines()
                            .next()
                            .unwrap_or("")
                            .trim_end_matches(" HTTP/1.1")
                            .to_string();
                        let body = text
                            .split_once("\r\n\r\n")
                            .and_then(|(_, b)| serde_json::from_str(b).ok())
                            .unwrap_or(Value::Null);
                        log.lock().unwrap_or_else(|p| p.into_inner()).push((line, body));
                        let said = if no.load(Ordering::SeqCst) {
                            (
                                "409 Nothing may send",
                                r#"{"error":"No TAK connection is switched on, connected and allowed to send."}"#,
                            )
                        } else {
                            ("200 OK", r#"{"ok":true,"uid":"corvus-1","sent_to":2}"#)
                        };
                        let _ = stream.write_all(
                            format!(
                                "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                said.0,
                                said.1.len(),
                                said.1
                            )
                            .as_bytes(),
                        );
                    });
                }
            });
            Backend { server, seen, refuse }
        }

        /// Answers the next requests with the service's refusal.
        fn refuse(&self, on: bool) {
            self.refuse.store(on, Ordering::SeqCst);
        }

        fn posts(&self, path: &str) -> Vec<Value> {
            self.seen
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .filter(|(l, _)| l == &format!("POST {path}"))
                .map(|(_, b)| b.clone())
                .collect()
        }
    }

    fn whole(request: &[u8]) -> bool {
        let text = String::from_utf8_lossy(request);
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            return false;
        };
        let want = head
            .lines()
            .find_map(|l| l.strip_prefix("Content-Length: ")?.parse().ok())
            .unwrap_or(0);
        body.len() >= want
    }

    /// Runs `f` with a host on the backend, as the registry does; `p` keeps its
    /// state between calls.
    fn with_host(
        p: &mut Tak,
        backend: &Backend,
        shapes: &mut ShapeSet,
        out: &mut Outbox,
        f: impl FnOnce(&mut Tak, &mut Host),
    ) {
        let ctx = corvus_api::egui::Context::default();
        let (mut saved, opts, mut bus, state) = (json!({}), Map::new(), Bus::default(), json!({}));
        let info = p.info();
        let mut host = Host::new(
            &ctx,
            &backend.server,
            &state,
            info,
            shapes,
            &mut saved,
            &opts,
            out,
            &mut bus,
        );
        f(p, &mut host);
    }

    /// Waits until the backend has seen a POST of `path`.
    fn posted(backend: &Backend, path: &str) -> Vec<Value> {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let posts = backend.posts(path);
            if !posts.is_empty() || Instant::now() >= end {
                return posts;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Runs the plugin until `ok` holds of what it has told the operator.
    fn wait_for(p: &mut Tak, backend: &Backend, shapes: &mut ShapeSet, out: &mut Outbox, ok: impl Fn(&Outbox) -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            with_host(p, backend, shapes, out, |p, h| p.poll_jobs(h));
            if ok(out) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("nothing was said of it; {:?}", out.notices);
    }

    /// Waits until the answer of what `p` asked has been told to the operator.
    fn answer_of(p: &mut Tak, backend: &Backend, shapes: &mut ShapeSet, out: &mut Outbox, said: &str) {
        wait_for(p, backend, shapes, out, |o| {
            o.notices
                .iter()
                .any(|(_, level, text)| *level == "info" && text.contains(said))
        });
    }

    #[test]
    fn a_route_is_drawn_point_by_point_then_sent() {
        let backend = Backend::new();
        let (mut p, mut shapes, mut out) = (Tak::default(), ShapeSet::new("tak"), Outbox::default());
        with_host(&mut p, &backend, &mut shapes, &mut out, |p, h| {
            p.set_mode(PlaceMode::Route, h);
            p.start_placing(h);
            assert!(p.form.placing);
            p.map_event(MapEvent::Picked([11.0, 48.0]), h);
            assert!(
                h.map().has(&format!("{PREVIEW_KEY}-pt-0")),
                "the first point shows a marker right away"
            );
            p.map_event(MapEvent::Picked([11.1, 48.1]), h);
            assert_eq!(p.form.points, [(48.0, 11.0), (48.1, 11.1)]);
            assert!(p.form.placing, "the pick is asked for again after every point");
            assert!(h.map().has(PREVIEW_KEY), "the line so far is on the map");
            assert!(h.map().has(&format!("{PREVIEW_KEY}-pt-1")));
            p.undo_point(h);
            assert_eq!(p.form.points, [(48.0, 11.0)]);
            assert!(!h.map().has(PREVIEW_KEY), "one point alone is no line");
            assert!(h.map().has(&format!("{PREVIEW_KEY}-pt-0")));
            assert!(!h.map().has(&format!("{PREVIEW_KEY}-pt-1")));
            p.map_event(MapEvent::Picked([11.2, 48.2]), h);
            p.map_event(MapEvent::PickCancelled, h);
            assert!(!p.form.placing, "Escape ends the drawing");
            assert_eq!(p.form.points.len(), 2, "the points stay until they are sent");
            p.map_event(MapEvent::Picked([11.9, 48.9]), h);
            assert_eq!(p.form.points.len(), 2, "a click no pick waits for adds nothing");
            p.form.marker_name = "Patrol".into();
            p.form.marker_remarks = "fly low".into();
            p.send_points(h);
            assert!(!p.form.placing, "the pick ends with the sending");
            assert_eq!(p.form.points.len(), 2, "the points stay until the answer");
            assert!(p.form.sending);
        });
        assert!(shapes.has(PREVIEW_KEY), "the preview stays until the answer too");
        let posts = posted(&backend, "/api/tak/route");
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert_eq!(posts[0]["callsign"], "Patrol");
        assert_eq!(posts[0]["remarks"], "fly low");
        assert_eq!(posts[0]["points"], json!([[48.0, 11.0], [48.2, 11.2]]));
        answer_of(
            &mut p,
            &backend,
            &mut shapes,
            &mut out,
            "Route sent to 2 connection(s).",
        );
        assert!(
            p.form.points.is_empty() && !p.form.sending,
            "the answer clears the drawing"
        );
        assert!(!shapes.has(PREVIEW_KEY), "the sent route takes its preview off");
    }

    #[test]
    fn a_refused_send_keeps_the_route_for_another_try() {
        let backend = Backend::new();
        backend.refuse(true);
        let (mut p, mut shapes, mut out) = (Tak::default(), ShapeSet::new("tak"), Outbox::default());
        with_host(&mut p, &backend, &mut shapes, &mut out, |p, h| {
            p.set_mode(PlaceMode::Route, h);
            p.start_placing(h);
            p.map_event(MapEvent::Picked([11.0, 48.0]), h);
            p.map_event(MapEvent::Picked([11.1, 48.1]), h);
            p.form.marker_name = "Patrol".into();
            p.send_points(h);
        });
        // The refusal says why, once, and keeps the work.
        wait_for(&mut p, &backend, &mut shapes, &mut out, |o| {
            o.notices
                .iter()
                .any(|(_, level, text)| *level == "warning" && text.contains("allowed to send"))
        });
        assert_eq!(p.form.points, [(48.0, 11.0), (48.1, 11.1)], "the points stay");
        assert!(!p.form.sending, "Send can be pressed again");
        assert!(shapes.has(PREVIEW_KEY), "the preview stays with the points");
        assert_eq!(
            out.notices.iter().filter(|(_, level, _)| *level == "warning").count(),
            1,
            "the refusal is the only warning"
        );
        // The second try goes out, and the answer clears what it sent.
        backend.refuse(false);
        with_host(&mut p, &backend, &mut shapes, &mut out, |p, h| p.send_points(h));
        answer_of(
            &mut p,
            &backend,
            &mut shapes,
            &mut out,
            "Route sent to 2 connection(s).",
        );
        assert!(p.form.points.is_empty() && !p.form.sending);
        assert!(!shapes.has(PREVIEW_KEY));
        let posts = posted(&backend, "/api/tak/route");
        assert_eq!(posts.len(), 2, "both tries were posted, {posts:?}");
        assert_eq!(posts[0]["points"], posts[1]["points"], "the same points go out again");
    }

    #[test]
    fn a_route_stops_at_what_the_core_takes_and_says_so_once() {
        let backend = Backend::new();
        let (mut p, mut shapes, mut out) = (Tak::default(), ShapeSet::new("tak"), Outbox::default());
        with_host(&mut p, &backend, &mut shapes, &mut out, |p, h| {
            p.set_mode(PlaceMode::Route, h);
            p.start_placing(h);
            for i in 0..model::ROUTE_MAX {
                p.map_event(MapEvent::Picked([11.0 + i as f64 / 1000.0, 48.0]), h);
            }
            assert_eq!(p.form.points.len(), model::ROUTE_MAX);
            for _ in 0..3 {
                p.map_event(MapEvent::Picked([11.9, 48.9]), h);
            }
            assert_eq!(
                p.form.points.len(),
                model::ROUTE_MAX,
                "a full route takes no more points"
            );
            assert!(p.form.placing, "the drawing itself goes on");
            p.undo_point(h);
            p.map_event(MapEvent::Picked([11.5, 48.5]), h);
            assert_eq!(p.form.points.len(), model::ROUTE_MAX, "room made is filled again");
        });
        let told = out
            .notices
            .iter()
            .filter(|(_, level, text)| *level == "warning" && text.contains("A route holds at most 100 points."))
            .count();
        assert_eq!(told, 1, "said once, not per further click: {:?}", out.notices);
        assert!(backend.posts("/api/tak/route").is_empty(), "nothing was sent");
    }

    #[test]
    fn switching_the_mode_or_closing_throws_a_half_drawn_route_away() {
        let backend = Backend::new();
        let (mut p, mut shapes, mut out) = (Tak::default(), ShapeSet::new("tak"), Outbox::default());
        with_host(&mut p, &backend, &mut shapes, &mut out, |p, h| {
            p.set_mode(PlaceMode::Route, h);
            p.start_placing(h);
            p.map_event(MapEvent::Picked([11.0, 48.0]), h);
            p.map_event(MapEvent::Picked([11.1, 48.1]), h);
            assert!(h.map().has(PREVIEW_KEY));
            p.set_mode(PlaceMode::Marker, h);
            assert!(p.form.points.is_empty() && !p.form.placing);
            assert!(!h.map().has(PREVIEW_KEY));
            p.set_mode(PlaceMode::Route, h);
            p.start_placing(h);
            p.map_event(MapEvent::Picked([11.0, 48.0]), h);
            p.drop_points(h);
            assert!(p.form.points.is_empty() && !p.form.placing);
            assert!(!h.map().has(PREVIEW_KEY));
            p.start_placing(h);
            p.map_event(MapEvent::Picked([11.0, 48.0]), h);
            p.close(h);
            assert!(p.form.points.is_empty() && !p.form.placing);
            assert!(!h.map().has(PREVIEW_KEY));
        });
        assert_eq!(out.pick, None);
        assert!(backend.posts("/api/tak/route").is_empty(), "nothing was sent");
    }

    #[test]
    fn a_drawing_is_collected_point_by_point_then_sent() {
        let backend = Backend::new();
        let (mut p, mut shapes, mut out) = (Tak::default(), ShapeSet::new("tak"), Outbox::default());
        with_host(&mut p, &backend, &mut shapes, &mut out, |p, h| {
            p.set_mode(PlaceMode::Drawing, h);
            assert_eq!(p.form.shape_kind, "polygon", "the polygon comes first");
            p.start_placing(h);
            p.map_event(MapEvent::Picked([11.64, 48.07]), h);
            p.map_event(MapEvent::Picked([11.65, 48.07]), h);
            p.send_points(h);
            assert!(!p.form.sending, "two corners are no drawing yet");
            p.map_event(MapEvent::Picked([11.65, 48.08]), h);
            let ring = h
                .map()
                .shapes()
                .iter()
                .find(|s| s.key == PREVIEW_KEY)
                .cloned()
                .expect("the preview is on the map");
            assert!(
                matches!(&ring.kind, Kind::Polygon { dashed: true, .. }),
                "three corners close the dashed ring: {:?}",
                ring.kind
            );
            p.map_event(MapEvent::PickCancelled, h);
            assert!(!p.form.placing, "Escape ends the picking");
            assert_eq!(p.form.points.len(), 3, "the corners stay");
            p.drop_points(h);
            assert!(p.form.points.is_empty(), "Cancel throws the drawing away");
        });
        assert!(!shapes.has(PREVIEW_KEY), "the cancel takes the preview off");

        // The drawing goes out on the second try; a refusal costs no work.
        backend.refuse(true);
        with_host(&mut p, &backend, &mut shapes, &mut out, |p, h| {
            p.start_placing(h);
            for at in [[11.64, 48.07], [11.65, 48.07], [11.65, 48.08]] {
                p.map_event(MapEvent::Picked(at), h);
            }
            p.form.marker_name = "Area 51".into();
            p.send_points(h);
        });
        wait_for(&mut p, &backend, &mut shapes, &mut out, |o| {
            o.notices
                .iter()
                .any(|(_, level, text)| *level == "warning" && text.contains("allowed to send"))
        });
        assert_eq!(p.form.points.len(), 3, "the corners stay for another try");
        assert!(shapes.has(PREVIEW_KEY), "the preview stays with them");
        backend.refuse(false);
        with_host(&mut p, &backend, &mut shapes, &mut out, |p, h| p.send_points(h));
        answer_of(
            &mut p,
            &backend,
            &mut shapes,
            &mut out,
            "Drawing sent to 2 connection(s).",
        );
        let posts = posted(&backend, "/api/tak/shape");
        assert_eq!(posts.len(), 2, "both tries were posted, {posts:?}");
        for post in &posts {
            assert_eq!(post["kind"], "polygon");
            assert_eq!(post["points"], json!([[48.07, 11.64], [48.07, 11.65], [48.08, 11.65]]));
        }
        assert_eq!(posts[0]["callsign"], "Area 51");
        assert!(
            p.form.points.is_empty() && !p.form.sending,
            "the answer clears the drawing"
        );
        assert!(!shapes.has(PREVIEW_KEY));
    }

    #[test]
    fn a_send_under_way_takes_no_second_one() {
        let backend = Backend::new();
        let (mut p, mut shapes, mut out) = (Tak::default(), ShapeSet::new("tak"), Outbox::default());
        with_host(&mut p, &backend, &mut shapes, &mut out, |p, h| {
            p.set_mode(PlaceMode::Drawing, h);
            p.start_placing(h);
            for at in [[11.64, 48.07], [11.65, 48.07], [11.65, 48.08]] {
                p.map_event(MapEvent::Picked(at), h);
            }
            p.form.marker_name = "Area 51".into();
            p.send_points(h);
            assert!(p.form.sending);
            let under_way = |p: &Tak| p.jobs.iter().filter(|j| matches!(j, Job::Act("shape", _))).count();
            assert_eq!(under_way(p), 1, "one send is under way");
            // A second Send of the same drawing does nothing while the first
            // is out, whatever the buttons allow.
            p.send_points(h);
            assert!(p.form.sending);
            assert_eq!(p.form.points.len(), 3, "the points are unchanged");
            assert_eq!(under_way(p), 1, "no second send was started");
        });
        answer_of(
            &mut p,
            &backend,
            &mut shapes,
            &mut out,
            "Drawing sent to 2 connection(s).",
        );
        assert!(p.form.points.is_empty() && !p.form.sending);
        let posts = posted(&backend, "/api/tak/shape");
        assert_eq!(posts.len(), 1, "exactly one POST went out, {posts:?}");
    }

    #[test]
    fn a_rectangle_stops_at_four_corners_and_needs_all_of_them() {
        let backend = Backend::new();
        let (mut p, mut shapes, mut out) = (Tak::default(), ShapeSet::new("tak"), Outbox::default());
        with_host(&mut p, &backend, &mut shapes, &mut out, |p, h| {
            p.set_mode(PlaceMode::Drawing, h);
            p.set_shape_kind("rectangle");
            p.start_placing(h);
            for at in [[11.64, 48.07], [11.64, 48.08], [11.65, 48.08]] {
                p.map_event(MapEvent::Picked(at), h);
            }
            p.send_points(h);
            assert!(!p.form.sending, "three corners are no rectangle yet");
            p.map_event(MapEvent::Picked([11.65, 48.07]), h);
            assert_eq!(p.form.points.len(), 4);
            for _ in 0..2 {
                p.map_event(MapEvent::Picked([11.9, 48.9]), h);
            }
            assert_eq!(p.form.points.len(), 4, "a rectangle has four corners");
            assert!(p.form.placing, "the picking goes on");
            p.send_points(h);
        });
        let told = out
            .notices
            .iter()
            .filter(|(_, level, text)| *level == "warning" && text.contains("A rectangle has four corners."))
            .count();
        assert_eq!(told, 1, "said once, not per further click: {:?}", out.notices);
        let posts = posted(&backend, "/api/tak/shape");
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert_eq!(posts[0]["kind"], "rectangle");
        assert_eq!(
            posts[0]["callsign"], "Rectangle",
            "the name stands in when the field is empty"
        );
        assert_eq!(
            posts[0]["points"],
            json!([[48.07, 11.64], [48.08, 11.64], [48.08, 11.65], [48.07, 11.65]])
        );
    }

    #[test]
    fn a_polygon_stops_at_what_the_core_takes() {
        let backend = Backend::new();
        let (mut p, mut shapes, mut out) = (Tak::default(), ShapeSet::new("tak"), Outbox::default());
        with_host(&mut p, &backend, &mut shapes, &mut out, |p, h| {
            p.set_mode(PlaceMode::Drawing, h);
            p.start_placing(h);
            for i in 0..model::ROUTE_MAX {
                p.map_event(MapEvent::Picked([11.0 + i as f64 / 1000.0, 48.0]), h);
            }
            for _ in 0..2 {
                p.map_event(MapEvent::Picked([11.9, 48.9]), h);
            }
            assert_eq!(p.form.points.len(), model::ROUTE_MAX, "the drawing is full");
            p.undo_point(h);
            p.map_event(MapEvent::Picked([11.5, 48.5]), h);
            assert_eq!(p.form.points.len(), model::ROUTE_MAX, "room made is filled again");
        });
        let told = out
            .notices
            .iter()
            .filter(|(_, level, text)| *level == "warning" && text.contains("A drawing holds at most 100 points."))
            .count();
        assert_eq!(told, 1, "said once, not per further click: {:?}", out.notices);
        assert!(backend.posts("/api/tak/shape").is_empty(), "nothing was sent");
    }

    #[test]
    fn markers_and_circles_are_placed_with_one_click() {
        let backend = Backend::new();
        let (mut p, mut shapes, mut out) = (Tak::default(), ShapeSet::new("tak"), Outbox::default());
        with_host(&mut p, &backend, &mut shapes, &mut out, |p, h| {
            assert_eq!(p.form.mode, PlaceMode::Marker);
            p.form.marker_affiliation = "hostile".into();
            p.form.marker_symbol = "G-E-V".into();
            p.form.marker_name = "T72".into();
            p.start_placing(h);
            p.map_event(MapEvent::Picked([11.6, 48.1]), h);
            assert!(!p.form.placing, "a marker is placed with one click");
            assert!(p.form.points.is_empty());
        });
        let posts = posted(&backend, "/api/tak/marker");
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert_eq!(posts[0]["type"], "a-h-G-E-V");
        assert_eq!(posts[0]["callsign"], "T72");
        assert_eq!(posts[0]["lat"], 48.1);
        assert_eq!(posts[0]["lon"], 11.6);

        with_host(&mut p, &backend, &mut shapes, &mut out, |p, h| {
            p.set_mode(PlaceMode::Circle, h);
            p.form.marker_name.clear();
            assert_eq!(p.form.radius, "500");
            p.start_placing(h);
            p.map_event(MapEvent::Picked([11.5, 48.5]), h);
            assert!(!p.form.placing);
        });
        let posts = posted(&backend, "/api/tak/circle");
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert_eq!(posts[0]["lat"], 48.5);
        assert_eq!(posts[0]["lon"], 11.5);
        assert_eq!(posts[0]["radius"], 500.0);
        assert_eq!(
            posts[0]["callsign"], "Circle",
            "the name stands in when the field is empty"
        );

        with_host(&mut p, &backend, &mut shapes, &mut out, |p, h| {
            p.form.radius = "wide".into();
            p.start_placing(h);
            p.map_event(MapEvent::Picked([11.5, 48.5]), h);
            assert!(!p.form.placing);
        });
        assert_eq!(backend.posts("/api/tak/circle").len(), 1, "nothing was sent");
        assert!(
            out.notices.iter().any(|(_, level, _)| *level == "warning"),
            "{:?}",
            out.notices
        );
    }
}
