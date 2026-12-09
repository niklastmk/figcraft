//! Home ▸ <team>: the team's files on the server in Preferences, as projects, when that server has
//! a team directory beside it (the gateway's `/board/…`, asked through [`Services::http`]). A
//! project is the part of a file's name before " · ". The sidebar lists the team, its projects and
//! its archive; the main area shows every project as a row of its newest files with their
//! previews (the server renders them), or one project's files, with the actions the member's
//! rights allow: a new file (design or board, private), copy a file's link, archive, make private,
//! rename or move it to another project. Opening a file joins it with its team link; until it is
//! there its preview shows with "Opening…". The desktop app connects to the team once with an
//! invitation link, which gives it the member's personal server address.
//!
//! [`Services::http`]: crate::Services::http

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll, Waker};

use egui::{Align2, Color32, CornerRadius, Id, Rect, Sense, Stroke, StrokeKind, Ui, pos2, vec2};
use figcraft_engine::live::Status;
use figcraft_engine::online::server_host;
use figcraft_engine::team::team_link;
use serde_json::{Value, json};

use crate::FigApp;
use crate::a11y;
use crate::home::Section;
use crate::i18n::{tr, trf, trn};
use crate::icons::{self, Icon};
use crate::services::{HttpFuture, HttpReply, HttpRequest, RepaintWaker};
use crate::theme::{Tokens, regular, semibold};
use crate::widgets;

/// Space between cards, across and down.
const GAP: f32 = 16.0;
const ROW_GAP: f32 = 20.0;
/// The narrowest a card gets before a row holds one fewer.
const CARD_MIN: f32 = 190.0;
const MAX_COLS: usize = 5;
/// Below a card's picture: its name and its detail line.
const CARD_TEXT: f32 = 42.0;
/// How often the list is asked again while it shows (seconds).
const REFRESH_SECS: f64 = 20.0;
/// The page a preview sits on (previews are drawn on a light page, like the files themselves).
const PAGE: Color32 = Color32::from_rgb(0xF5, 0xF5, 0xF5);

/// What the server in Preferences said about a team directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Dir {
    /// Not asked yet (or the server in Preferences changed).
    #[default]
    Unknown,
    Asking,
    Ready,
    /// The server has no team directory (or none is set).
    Missing,
    /// It has one, but this browser or address isn't invited.
    Refused,
    /// It couldn't be reached (why).
    Offline(String),
}

/// Who you are in the team ([`/board/me`]).
#[derive(Clone, Debug, Default)]
struct Me {
    access: String,
    admin: bool,
    team: String,
    host: String,
    /// The browser build's address on the server (`https://host/app/`).
    web: String,
    last_project: Option<String>,
}

impl Me {
    fn can_edit(&self) -> bool {
        self.admin || self.access == "edit"
    }

    /// The site's own address (`https://host`), for the links to send around.
    fn site(&self) -> String {
        let web = self.web.trim_end_matches('/');
        web.strip_suffix("/app").unwrap_or(web).to_string()
    }
}

/// A file of the team ([`/board/files`]).
#[derive(Clone, Debug, Default)]
struct File {
    id: String,
    name: String,
    project: Option<String>,
    title: String,
    people: u64,
    /// When it last changed (milliseconds since 1970).
    changed: f64,
    /// Its preview's version (`None`: none yet).
    preview: Option<String>,
    archived: bool,
    /// Only you see it.
    private: bool,
    /// Its short link, for everyone invited.
    link: String,
}

/// What a request in flight was for.
enum Ask {
    Me,
    Files,
    Preview {
        id: String,
        version: String,
    },
    /// An action on a file: what to say once it is done.
    Action {
        done: String,
    },
    /// A new private file told to the directory once it is on the server.
    MadePrivate,
    /// Nothing to report (a private file's intent).
    Quiet,
    /// The desktop app's "Connect to team" (its invitation link).
    Connect,
}

struct InFlight {
    ask: Ask,
    /// The directory it went to: an answer from a server no longer in Preferences is dropped.
    base: String,
    future: HttpFuture,
}

/// A file's preview picture.
enum Picture {
    Loading(String),
    Shown { version: String, texture: egui::TextureHandle },
    Failed(String),
}

/// What the main area shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum View {
    /// Every project, a row each.
    #[default]
    All,
    /// One project's files (`None`: the files without a project).
    Project(Option<String>),
}

/// The New file dialog.
#[derive(Clone, Debug, Default)]
struct NewFile {
    name: String,
    project: String,
    new_project: bool,
    board: bool,
    private: bool,
    focus: bool,
}

/// The Rename or move dialog of a file.
#[derive(Clone, Debug, Default)]
struct Rename {
    id: String,
    project: String,
    title: String,
    focus_project: bool,
    focus: bool,
}

/// A file being opened from the team section: its preview shows until it is there.
#[derive(Clone, Debug)]
struct Opening {
    id: String,
    session: u64,
}

/// UI state of the team section.
#[derive(Default)]
pub struct TeamUi {
    /// The server in Preferences the state below is about.
    server: String,
    dir: Dir,
    me: Option<Me>,
    files: Vec<File>,
    files_error: Option<String>,
    /// When the files were last asked for (`egui` time), `None`: ask now.
    files_at: Option<f64>,
    in_flight: Vec<InFlight>,
    pictures: HashMap<String, Picture>,
    pub view: View,
    /// The Archive tab instead of the current files.
    pub archive: bool,
    query: String,
    /// Projects whose row shows all their files.
    open_rows: BTreeSet<String>,
    new_file: Option<NewFile>,
    rename: Option<Rename>,
    opening: Option<Opening>,
    /// A new private file on its way to the server: its live session.
    private_after: Option<(u64, u32)>,
    /// The invitation link typed into "Connect to team", and why the last try failed.
    connect_link: String,
    connect_error: Option<String>,
    /// A place asked for before the files were there (`#project=…` in the browser's address).
    wanted: Option<String>,
    /// Show the team section as soon as the directory answers (the browser build's start).
    start_here: bool,
    /// The project of the file opened last from here.
    last_project: Option<String>,
    /// The frame the section last drew in.
    drawn: Option<u64>,
}

impl TeamUi {
    /// Open the team section once its directory answers: `place` is "team", "archive" or
    /// "project=<slug or name>" (the browser build's address, `ui.set {homeTeam}`).
    pub fn start_at(&mut self, place: &str) {
        self.start_here = true;
        self.go(place);
    }

    /// Show `place` ("team", "archive", "project=<slug or name>", or a project's name).
    pub fn go(&mut self, place: &str) {
        let place = place.trim();
        self.archive = false;
        match place {
            "" | "team" | "all" => self.view = View::All,
            "archive" => {
                self.view = View::All;
                self.archive = true;
            }
            _ => {
                let wanted = place.strip_prefix("project=").unwrap_or(place).to_string();
                self.view = View::All;
                self.wanted = Some(wanted);
                self.settle_wanted();
            }
        }
    }

    /// A wanted project, by name or by its slug, once the files are there.
    fn settle_wanted(&mut self) {
        let Some(wanted) = self.wanted.clone() else { return };
        if self.files.is_empty() {
            return;
        }
        let found = self.files.iter().filter_map(|f| f.project.as_ref()).find(|p| p.as_str() == wanted || slug(p) == slug(&wanted));
        if let Some(p) = found {
            self.view = View::Project(Some(p.clone()));
        }
        self.wanted = None;
    }

    fn ready(&self) -> bool {
        self.dir == Dir::Ready
    }

    fn asking(&self, what: fn(&Ask) -> bool) -> bool {
        self.in_flight.iter().any(|f| what(&f.ask))
    }
}

/// Whether the server in Preferences has a team directory this app is let into.
pub fn ready(app: &FigApp) -> bool {
    app.ui.team.ready()
}

/// The team directory beside `server` (`wss://host/path/` → `https://host/path/board/`).
fn base(server: &str) -> Option<String> {
    let s = server.trim();
    let (scheme, rest) = s.strip_prefix("wss://").map(|r| ("https://", r)).or_else(|| s.strip_prefix("ws://").map(|r| ("http://", r)))?;
    if rest.is_empty() || rest.contains(['?', '#', ' ']) {
        return None;
    }
    let slash = if rest.ends_with('/') { "" } else { "/" };
    Some(format!("{scheme}{rest}{slash}board/"))
}

/// A project's name in the address of its page, as the gateway makes it.
fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.to_lowercase().chars() {
        match c {
            'ä' => out.push_str("ae"),
            'ö' => out.push_str("oe"),
            'ü' => out.push_str("ue"),
            'ß' => out.push_str("ss"),
            c if c.is_ascii_alphanumeric() => out.push(c),
            _ if !out.ends_with('-') => out.push('-'),
            _ => {}
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() { "projekt".to_string() } else { out }
}

/// A file's full name on the server: "Project · Title", or the title alone.
fn full_name(project: &str, title: &str) -> String {
    let (p, t) = (project.trim(), title.trim());
    if p.is_empty() { t.to_string() } else { format!("{p} · {t}") }
}

// ---- requests ---------------------------------------------------------------------------------

/// Send a request to the directory of the server in Preferences.
fn ask(app: &mut FigApp, what: Ask, method: &'static str, path: &str, body: Option<Value>) -> bool {
    let Some(base) = base(&app.session.prefs.publish_server) else { return false };
    let req = HttpRequest { method, url: format!("{base}{path}"), body: body.map(|b| b.to_string()) };
    let Some(future) = app.services.http(req) else { return false };
    app.ui.team.in_flight.push(InFlight { ask: what, base, future });
    true
}

/// Each frame: hand on the answers that arrived, ask what the section needs next.
pub fn tick(app: &mut FigApp, ctx: &egui::Context) {
    poll(app, ctx);
    let server = app.session.prefs.publish_server.trim().to_string();
    let team = &mut app.ui.team;
    if server != team.server {
        let start = team.start_here;
        let wanted = team.wanted.take();
        *team = TeamUi { server: server.clone(), start_here: start, wanted, ..TeamUi::default() };
    }
    let public =
        option_env!("FIGCRAFT_DEFAULT_SERVER").is_none() && figcraft_engine::online::same_server(&server, figcraft_engine::live::DEFAULT_SERVER);
    if team.dir == Dir::Unknown {
        if server.is_empty() || public || base(&server).is_none() {
            team.dir = Dir::Missing;
        } else if ask(app, Ask::Me, "GET", "me", None) {
            app.ui.team.dir = Dir::Asking;
        } else {
            app.ui.team.dir = Dir::Missing;
        }
    }
    let now = ctx.input(|i| i.time);
    let team = &app.ui.team;
    let visible = team.drawn.is_some_and(|d| d.saturating_add(2) >= ctx.cumulative_frame_nr());
    let due = team.files_at.is_none_or(|at| visible && now - at > REFRESH_SECS);
    if team.ready() && due && !team.asking(|a| matches!(a, Ask::Files)) {
        app.ui.team.files_at = Some(now);
        ask(app, Ask::Files, "GET", "files", None);
        if !app.ui.team.asking(|a| matches!(a, Ask::Me)) {
            ask(app, Ask::Me, "GET", "me", None);
        }
    }
    // A new private file: once it is on the server, it becomes private by its id (the directory
    // hid it by its name meanwhile).
    if let Some((session, tries)) = app.ui.team.private_after
        && !app.ui.team.asking(|a| matches!(a, Ask::MadePrivate))
    {
        let file = app.session.live.get(session).and_then(|l| l.published.as_ref()).map(|p| p.file.clone());
        match file {
            Some(id) if tries < 5 => {
                app.ui.team.private_after = Some((session, tries + 1));
                ask(app, Ask::MadePrivate, "POST", "private", Some(json!({"id": id, "private": true})));
            }
            Some(_) => app.ui.team.private_after = None,
            None if app.session.live.get(session).is_none() => app.ui.team.private_after = None,
            None => {}
        }
    }
    // The file being opened is there (or the join was left): the loading card goes.
    if let Some(op) = &app.ui.team.opening
        && app.ui.live.home_join != Some(op.session)
    {
        app.ui.team.opening = None;
    }
}

/// Poll the requests in flight; hand on each answer.
fn poll(app: &mut FigApp, ctx: &egui::Context) {
    if app.ui.team.in_flight.is_empty() {
        return;
    }
    let waker = Waker::from(Arc::new(RepaintWaker(ctx.clone())));
    let mut cx = TaskContext::from_waker(&waker);
    let mut done = Vec::new();
    let mut i = 0;
    while i < app.ui.team.in_flight.len() {
        let ready = match app.ui.team.in_flight.get_mut(i) {
            Some(f) => f.future.as_mut().poll(&mut cx),
            None => break,
        };
        match ready {
            Poll::Ready(reply) => {
                let f = app.ui.team.in_flight.swap_remove(i);
                done.push((f.ask, f.base, reply));
            }
            Poll::Pending => i += 1,
        }
    }
    let current = base(&app.session.prefs.publish_server).unwrap_or_default();
    for (what, from, reply) in done {
        if from == current || matches!(what, Ask::Connect) {
            answer(app, ctx, what, reply);
        }
    }
}

/// The text of an answer's `error`, else its status.
fn error_text(reply: &HttpReply) -> String {
    serde_json::from_slice::<Value>(&reply.body)
        .ok()
        .and_then(|v| v["error"].as_str().map(str::to_string))
        .unwrap_or_else(|| trf("The team server answered {status}.", &[("status", &reply.status)]))
}

fn answer(app: &mut FigApp, ctx: &egui::Context, what: Ask, reply: Result<HttpReply, String>) {
    match what {
        Ask::Me => {
            let team = &mut app.ui.team;
            match &reply {
                Ok(r) if r.status == 200 => match parse_me(&r.body) {
                    Some(me) => {
                        let first = team.me.is_none();
                        team.me = Some(me);
                        team.dir = Dir::Ready;
                        if first {
                            team.files_at = None;
                        }
                        if team.start_here {
                            team.start_here = false;
                            app.ui.home_view.section = Section::Team;
                        }
                    }
                    None => team.dir = Dir::Missing,
                },
                Ok(r) if r.status == 403 => team.dir = Dir::Refused,
                // A directory that answered before keeps its state through a passing failure.
                Ok(_) | Err(_) if team.dir == Dir::Ready => {}
                Ok(_) => team.dir = Dir::Missing,
                Err(why) => team.dir = Dir::Offline(why.clone()),
            }
        }
        Ask::Files => match reply {
            Ok(r) if r.status == 200 => match serde_json::from_slice::<Value>(&r.body) {
                Ok(v) => {
                    let team = &mut app.ui.team;
                    team.files = v["files"].as_array().map(|a| a.iter().filter_map(parse_file).collect()).unwrap_or_default();
                    team.files_error = None;
                    team.settle_wanted();
                }
                Err(_) => app.ui.team.files_error = Some(tr("The team server sent a list this app can't read.").to_string()),
            },
            Ok(r) => app.ui.team.files_error = Some(error_text(&r)),
            Err(why) => app.ui.team.files_error = Some(trf("Couldn't reach the team server: {why}", &[("why", &why)])),
        },
        Ask::Preview { id, version } => {
            let picture = match reply {
                Ok(r) if r.status == 200 => match image::load_from_memory(&r.body) {
                    Ok(img) => {
                        let rgba = img.to_rgba8();
                        let size = [rgba.width() as usize, rgba.height() as usize];
                        let image = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                        let texture = ctx.load_texture(format!("team-preview-{id}"), image, egui::TextureOptions::LINEAR);
                        Picture::Shown { version, texture }
                    }
                    Err(_) => Picture::Failed(version),
                },
                _ => Picture::Failed(version),
            };
            app.ui.team.pictures.insert(id, picture);
        }
        Ask::Action { done } => {
            match reply {
                Ok(r) if r.status == 200 => app.toast(done),
                Ok(r) => app.toast(error_text(&r)),
                Err(why) => app.toast(trf("Couldn't reach the team server: {why}", &[("why", &why)])),
            }
            app.ui.team.files_at = None;
        }
        Ask::MadePrivate => {
            if matches!(reply, Ok(ref r) if r.status == 200) {
                app.ui.team.private_after = None;
                app.ui.team.files_at = None;
            }
        }
        Ask::Quiet => {}
        Ask::Connect => connected(app, reply),
    }
}

fn parse_me(body: &[u8]) -> Option<Me> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
    // A directory names its team; anything else at this address isn't one.
    let team = s("team");
    if team.is_empty() {
        return None;
    }
    Some(Me {
        access: s("access"),
        admin: v["admin"].as_bool().unwrap_or(false),
        team,
        host: s("host"),
        web: s("web"),
        last_project: v["lastProject"].as_str().map(str::to_string),
    })
}

fn parse_file(v: &Value) -> Option<File> {
    let id = v["id"].as_str()?.to_string();
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let clean = |s: &str| s.trim().chars().filter(|c| !c.is_control()).take(256).collect::<String>();
    let name = clean(v["name"].as_str().unwrap_or_default());
    Some(File {
        project: v["project"].as_str().map(clean).filter(|p| !p.is_empty()),
        title: v["title"].as_str().map(clean).filter(|t| !t.is_empty()).unwrap_or_else(|| name.clone()),
        name,
        people: v["people"].as_u64().unwrap_or(0),
        changed: v["changed"].as_f64().unwrap_or(0.0),
        preview: v["preview"].as_str().map(str::to_string),
        archived: v["archived"].as_bool().unwrap_or(false),
        private: v["private"].as_bool().unwrap_or(false),
        link: v["link"].as_str().unwrap_or_default().to_string(),
        id,
    })
}

/// Ask for `f`'s preview if it has one this app hasn't got.
fn want_preview(app: &mut FigApp, f: &File) {
    let Some(version) = &f.preview else { return };
    let have = match app.ui.team.pictures.get(&f.id) {
        Some(Picture::Loading(v) | Picture::Failed(v)) | Some(Picture::Shown { version: v, .. }) => v == version,
        None => false,
    };
    if !have {
        let what = Ask::Preview { id: f.id.clone(), version: version.clone() };
        if ask(app, what, "GET", &format!("preview/{}?v={}", f.id, url_escape(version)), None) {
            app.ui.team.pictures.insert(f.id.clone(), Picture::Loading(version.clone()));
        }
    }
}

fn url_escape(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => char::from(b).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn picture(app: &FigApp, id: &str) -> Option<egui::TextureHandle> {
    match app.ui.team.pictures.get(id) {
        Some(Picture::Shown { texture, .. }) => Some(texture.clone()),
        _ => None,
    }
}

// ---- actions ----------------------------------------------------------------------------------

/// Join `f` with its team link; its preview shows until it is there.
fn open(app: &mut FigApp, f: &File) {
    let server = app.session.prefs.publish_server.trim().to_string();
    let Some(r) = app.run("collab.join", json!({"link": team_link(&server, &f.id)})) else { return };
    app.ui.team.last_project = f.project.clone();
    if r["alreadyOpen"] == true && !r["document"].is_null() {
        app.ui.home = false;
        return;
    }
    if let Some(session) = r["session"].as_u64() {
        app.ui.live.home_join = Some(session);
        app.ui.team.opening = Some(Opening { id: f.id.clone(), session });
    }
}

/// Leave the join of the file being opened.
fn stop_opening(app: &mut FigApp) {
    if let Some(op) = app.ui.team.opening.take() {
        app.run("collab.leave", json!({"session": op.session}));
        app.ui.live.home_join = None;
    }
}

fn post(app: &mut FigApp, path: &str, body: Value, done: String) {
    if !ask(app, Ask::Action { done }, "POST", path, Some(body)) {
        app.toast(tr("This app can't reach the team server."));
    }
}

/// The New file dialog, for `project` (none: the one shown, or none).
fn open_new(app: &mut FigApp, project: Option<String>) {
    // From the team's start: the project opened last (most new files belong to it).
    let last = app.ui.team.last_project.clone().or_else(|| app.ui.team.me.as_ref().and_then(|m| m.last_project.clone()));
    let project = project.or_else(|| match &app.ui.team.view {
        View::Project(p) => p.clone(),
        View::All => last,
    });
    app.ui.team.new_file = Some(NewFile { project: project.unwrap_or_default(), focus: true, ..NewFile::default() });
}

/// Make the new file: a design or a board, named "Project · Name", put on the team's server at
/// once (and kept private when asked).
fn create(app: &mut FigApp, nf: &NewFile) {
    let name = full_name(&nf.project, &nf.name);
    if nf.private {
        ask(app, Ask::Quiet, "POST", "private-intent", Some(json!({"name": name})));
    }
    let cmd = if nf.board { "file.newBoard" } else { "file.new" };
    if app.run(cmd, json!({"name": name})).is_none() {
        return;
    }
    app.ui.home = false;
    let server = app.session.prefs.publish_server.trim().to_string();
    let session = app.run("collab.publish", json!({"server": server, "name": name})).and_then(|r| r["session"].as_u64());
    let project = nf.project.trim();
    app.ui.team.last_project = (!project.is_empty()).then(|| project.to_string());
    if nf.private {
        app.ui.team.private_after = session.map(|s| (s, 0));
    }
    app.ui.team.files_at = None;
}

/// The desktop app's "Connect to team": an invitation link gives the member's personal address;
/// a server address is taken as it is.
fn start_connect(app: &mut FigApp) {
    let link = app.ui.team.connect_link.trim().to_string();
    app.ui.team.connect_error = None;
    if link.starts_with("wss://") || link.starts_with("ws://") {
        return use_server(app, &link, None);
    }
    let ok = (link.starts_with("https://") || link.starts_with("http://")) && link.contains("/join/");
    if !ok {
        app.ui.team.connect_error = Some(tr("That isn't an invitation link. It looks like https://…/join/…").to_string());
        return;
    }
    let link = link.split(['?', '#']).next().unwrap_or_default().trim_end_matches('/').to_string();
    let req = HttpRequest { method: "GET", url: format!("{link}?app=1"), body: None };
    match app.services.http(req) {
        Some(future) => app.ui.team.in_flight.push(InFlight { ask: Ask::Connect, base: String::new(), future }),
        None => app.ui.team.connect_error = Some(tr("This app can't reach the team server.").to_string()),
    }
}

fn connected(app: &mut FigApp, reply: Result<HttpReply, String>) {
    match reply {
        Ok(r) if r.status == 200 => {
            let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
            match v["server"].as_str() {
                Some(server) => use_server(app, server, v["team"].as_str()),
                None => app.ui.team.connect_error = Some(tr("The team server sent an answer this app can't read.").to_string()),
            }
        }
        Ok(r) => app.ui.team.connect_error = Some(error_text(&r)),
        Err(why) => app.ui.team.connect_error = Some(trf("Couldn't reach the team server: {why}", &[("why", &why)])),
    }
}

/// Put `server` in Preferences (and keep it): the team section asks it at once.
fn use_server(app: &mut FigApp, server: &str, team: Option<&str>) {
    if app.run("pref.publishServer", json!({"url": server})).is_none() {
        app.ui.team.connect_error = Some(tr("That address isn't a server address.").to_string());
        return;
    }
    app.services.save_prefs(&app.session.prefs);
    app.ui.team.connect_link.clear();
    app.ui.team.start_here = true;
    match team {
        Some(team) => app.toast(trf("Connected to {team}", &[("team", &team)])),
        None => app.toast(tr("Server set in Preferences")),
    }
}

// ---- the sidebar ------------------------------------------------------------------------------

/// The team's place in the home sidebar, from `y` down (not past `bottom`): the team, its
/// projects and its archive; on the desktop without a team, "Connect to team". Returns the next
/// free `y`.
pub fn sidebar(app: &mut FigApp, ui: &mut Ui, t: &Tokens, left: Rect, mut y: f32, bottom: f32) -> f32 {
    let team = &app.ui.team;
    let last = team.last_project.clone().or_else(|| team.me.as_ref().and_then(|m| m.last_project.clone()));
    let desktop = !cfg!(target_arch = "wasm32");
    let offline = matches!(team.dir, Dir::Offline(_));
    if !(team.ready() || offline || (desktop && matches!(team.dir, Dir::Missing | Dir::Refused))) {
        return y;
    }
    let width = left.width() - 16.0;
    ui.painter().line_segment([pos2(left.min.x + 12.0, y + 4.0), pos2(left.max.x - 12.0, y + 4.0)], Stroke::new(1.0, t.border));
    y += 14.0;
    ui.painter().text(pos2(left.min.x + 18.0, y + 6.0), Align2::LEFT_CENTER, tr("Team"), semibold(11.0), t.text_secondary);
    y += 18.0;
    let here = app.ui.home_view.file_query.trim().is_empty() && app.ui.home_view.section == Section::Team;
    let row = |y: f32, h: f32| Rect::from_min_size(pos2(left.min.x + 8.0, y), vec2(width, h));
    if !team.ready() {
        let label = if offline { tr("Team server unreachable") } else { tr("Connect to team") };
        let icon = if offline { Icon::LiveDisconnected } else { Icon::Plus };
        if side_row(ui, t, row(y, 32.0), Id::unique("team_connect_row"), Some(icon), label, "", here, None, false) {
            go_home(app, View::All, false);
            if offline {
                app.ui.team.dir = Dir::Unknown;
            }
        }
        return y + 34.0;
    }
    let name = team.me.as_ref().map(|m| m.team.clone()).unwrap_or_default();
    let (view, archive) = (team.view.clone(), team.archive);
    if side_row(
        ui,
        t,
        row(y, 32.0),
        Id::unique("team_row"),
        Some(Icon::Library),
        &name,
        "",
        here && view == View::All && !archive,
        Some(t.success),
        true,
    ) {
        go_home(app, View::All, false);
    }
    y += 34.0;
    let listed: Vec<(String, usize)> =
        projects(&app.ui.team.files, false, last.as_deref()).into_iter().filter_map(|(p, l)| Some((p?, l.len()))).collect();
    for (project, count) in listed {
        if y + 28.0 > bottom - 34.0 {
            break;
        }
        let current = here && !archive && view == View::Project(Some(project.clone()));
        let count = count.to_string();
        if side_row(
            ui,
            t,
            row(y, 28.0).with_min_x(left.min.x + 34.0),
            Id::unique(("team_project_row", &project)),
            None,
            &project,
            &count,
            current,
            None,
            false,
        ) {
            go_home(app, View::Project(Some(project.clone())), false);
        }
        y += 28.0;
    }
    if y + 28.0 <= bottom {
        let current = here && archive;
        if side_row(
            ui,
            t,
            row(y, 28.0).with_min_x(left.min.x + 34.0),
            Id::unique("team_archive_row"),
            Some(Icon::Clock),
            tr("Archive|place"),
            "",
            current,
            None,
            false,
        ) {
            go_home(app, View::All, true);
        }
        y += 30.0;
    }
    y
}

fn go_home(app: &mut FigApp, view: View, archive: bool) {
    app.ui.home_view.section = Section::Team;
    app.ui.home_view.file_query.clear();
    app.ui.team.view = view;
    app.ui.team.archive = archive;
    app.ui.team.files_at = None;
}

/// A sidebar row: its icon (or none, indented), label and what trails it (a count, or a dot).
#[allow(clippy::too_many_arguments)]
fn side_row(
    ui: &mut Ui,
    t: &Tokens,
    r: Rect,
    id: Id,
    icon: Option<Icon>,
    label: &str,
    trail: &str,
    current: bool,
    dot: Option<Color32>,
    strong: bool,
) -> bool {
    let resp = ui.interact(r, id, Sense::click());
    a11y::tab(&resp, label, current);
    if current || resp.hovered() {
        ui.painter().rect_filled(r, CornerRadius::same(5), if current { t.selected_row } else { t.hover });
    }
    let mut x = r.min.x + 10.0;
    if let Some(icon) = icon {
        icons::paint(ui.painter(), Rect::from_min_size(pos2(x, r.center().y - 8.0), vec2(16.0, 16.0)), icon, t.icon);
        x += 26.0;
    }
    let font = if strong || current { semibold(12.0) } else { regular(12.0) };
    let room = (r.max.x - x - 28.0).max(20.0);
    let ink = if strong || current { t.text } else { t.text_secondary };
    ui.painter().text(pos2(x, r.center().y), Align2::LEFT_CENTER, widgets::elide_font(ui, label, room, font.clone()), font, ink);
    if let Some(c) = dot {
        ui.painter().circle_filled(pos2(r.max.x - 12.0, r.center().y), 3.5, c);
    } else if !trail.is_empty() {
        ui.painter().text(pos2(r.max.x - 10.0, r.center().y), Align2::RIGHT_CENTER, trail, regular(11.0), t.text_secondary);
    }
    resp.clicked()
}

// ---- the main area ----------------------------------------------------------------------------

/// The files grouped by project, newest project first (the last one opened before all, files
/// without a project last), each project's files newest first; `archived` picks the archive.
fn projects<'a>(files: &'a [File], archived: bool, last: Option<&str>) -> Vec<(Option<String>, Vec<&'a File>)> {
    let mut groups: BTreeMap<Option<String>, Vec<&File>> = BTreeMap::new();
    for f in files.iter().filter(|f| f.archived == archived) {
        groups.entry(f.project.clone()).or_default().push(f);
    }
    let mut out: Vec<(Option<String>, Vec<&File>)> = groups.into_iter().collect();
    for (_, list) in &mut out {
        list.sort_by(|a, b| b.changed.total_cmp(&a.changed));
    }
    let newest = |list: &[&File]| list.first().map_or(0.0, |f| f.changed);
    out.sort_by(|(pa, la), (pb, lb)| {
        let first = |p: &Option<String>| p.is_some() && p.as_deref() == last;
        first(pb).cmp(&first(pa)).then(pa.is_none().cmp(&pb.is_none())).then(newest(lb).total_cmp(&newest(la)))
    });
    out
}

/// "Changed 12 min ago", from milliseconds since 1970.
fn changed_text(ms: f64) -> String {
    let now = web_time::SystemTime::now().duration_since(web_time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let secs = (now - ms / 1000.0).max(0.0);
    let whole = |x: f64| x.floor() as usize;
    if ms <= 0.0 {
        String::new()
    } else if secs < 60.0 {
        tr("Changed just now").to_string()
    } else if secs < 3600.0 {
        trn("Changed {n} min ago", whole(secs / 60.0), &[])
    } else if secs < 86_400.0 {
        trn("Changed {n} hours ago", whole(secs / 3600.0), &[])
    } else if secs < 2.0 * 86_400.0 {
        tr("Changed yesterday").to_string()
    } else if secs < 7.0 * 86_400.0 {
        trn("Changed {n} days ago", whole(secs / 86_400.0), &[])
    } else {
        let date = figcraft_engine::live::utc_date((ms / 1000.0) as u64);
        trf("Changed {date}", &[("date", &date.get(..10).unwrap_or(&date))])
    }
}

/// What a card says under its name.
fn detail(f: &File) -> String {
    let changed = changed_text(f.changed);
    if f.private {
        trf("Only you · {changed}", &[("changed", &changed)])
    } else if f.people > 0 {
        trf("{n} in it · {changed}", &[("n", &f.people), ("changed", &changed)])
    } else {
        changed
    }
}

/// The team section in `area` (laid out like Home ▸ Online).
pub fn section(app: &mut FigApp, ui: &mut Ui, area: Rect, t: &Tokens) {
    let ctx = ui.ctx().clone();
    app.ui.team.drawn = Some(ctx.cumulative_frame_nr());
    ctx.request_repaint_after(std::time::Duration::from_secs_f64(REFRESH_SECS));
    if opening(app, ui, area, t) {
        return;
    }
    ui.scope_builder(egui::UiBuilder::new().max_rect(area).layout(egui::Layout::top_down(egui::Align::Min)), |ui| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
        ui.spacing_mut().item_spacing.y = 6.0;
        let server = app.session.prefs.publish_server.trim().to_string();
        match app.ui.team.dir.clone() {
            Dir::Ready => browser(app, ui, t),
            Dir::Unknown | Dir::Asking => {
                heading(ui, t, tr("Team"));
                widgets::label(ui, &trf("Asking {server}…", &[("server", &server_host(&server))]), t.text_secondary);
            }
            Dir::Offline(why) => {
                heading(ui, t, tr("Team"));
                widgets::label(ui, &trf("Couldn't reach {server}: {why}", &[("server", &server_host(&server)), ("why", &why)]), t.danger);
                if widgets::button(ui, tr("Try again"), false, true).clicked() {
                    app.ui.team.dir = Dir::Unknown;
                }
            }
            Dir::Missing | Dir::Refused if !cfg!(target_arch = "wasm32") => connect(app, ui, t),
            Dir::Refused => {
                heading(ui, t, tr("Team"));
                widgets::label(ui, tr("This browser isn't invited to the team. Open your invitation link once."), t.text_secondary);
            }
            Dir::Missing => {
                heading(ui, t, tr("Team"));
                widgets::label(ui, tr("The server in Preferences has no team directory."), t.text_secondary);
            }
        }
    });
}

fn heading(ui: &mut Ui, t: &Tokens, text: &str) {
    ui.label(egui::RichText::new(text).font(semibold(20.0)).color(t.text));
}

/// The desktop app without a team: connect with an invitation link.
fn connect(app: &mut FigApp, ui: &mut Ui, t: &Tokens) {
    ui.add_space(24.0);
    heading(ui, t, tr("Connect to your team"));
    widgets::label(
        ui,
        tr("Paste your invitation link once. Your team's projects then stay here on the left, after every restart."),
        t.text_secondary,
    );
    ui.add_space(8.0);
    let width = ui.available_width().min(460.0);
    let resp = widgets::text_input(ui, Id::unique("team_connect_link"), &mut app.ui.team.connect_link, width, "https://…/join/…");
    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
    let busy = app.ui.team.asking(|a| matches!(a, Ask::Connect));
    let typed = !app.ui.team.connect_link.trim().is_empty();
    ui.add_space(4.0);
    if (widgets::button(ui, if busy { tr("Connecting…") } else { tr("Connect") }, true, typed && !busy).clicked() || (enter && typed)) && !busy {
        start_connect(app);
    }
    if let Some(why) = app.ui.team.connect_error.clone() {
        widgets::label(ui, &why, t.danger);
    }
    ui.add_space(8.0);
    widgets::label(
        ui,
        tr("No account needed. The link is your key: the app gets your personal server address from it and puts it in Preferences."),
        t.text_secondary,
    );
}

/// The team's projects and files.
fn browser(app: &mut FigApp, ui: &mut Ui, t: &Tokens) {
    let me = app.ui.team.me.clone().unwrap_or_default();
    let files = app.ui.team.files.clone();
    let (view, archive) = (app.ui.team.view.clone(), app.ui.team.archive);
    let query = app.ui.team.query.trim().to_lowercase();
    let edit = me.can_edit();
    let matches = |f: &File| query.is_empty() || f.name.to_lowercase().contains(&query);
    let in_view = |f: &File| match &view {
        View::All => true,
        View::Project(p) => &f.project == p,
    };
    let (now_n, archived_n) = files.iter().filter(|f| in_view(f)).fold((0, 0), |(a, b), f| if f.archived { (a, b + 1) } else { (a + 1, b) });

    // Heading: the team (or the project), what it holds, search and the new file button.
    if let View::Project(_) = view
        && link_button(ui, t, tr("← All projects"))
    {
        app.ui.team.view = View::All;
    }
    let (title, sub) = match &view {
        View::All => {
            let n = projects(&files, false, None).iter().filter(|(p, _)| p.is_some()).count();
            let rights = match me.access.as_str() {
                _ if me.admin || me.access == "edit" => tr("you may edit"),
                "comment" => tr("you may comment"),
                _ => tr("you may view"),
            };
            (me.team.clone(), format!("{} · {} · {} · {rights}", me.host, trn("{n} projects", n, &[]), trn("{n} files", now_n, &[])))
        }
        View::Project(p) => (p.clone().unwrap_or_else(|| tr("No project").to_string()), trn("{n} files", now_n, &[])),
    };
    let project = match &view {
        View::Project(p) => p.clone(),
        View::All => None,
    };
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(egui::RichText::new(&title).font(semibold(20.0)).color(t.text));
            widgets::label(ui, &sub, t.text_secondary);
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if edit && !archive {
                let label = match &project {
                    Some(p) => trf("+ New file in {project}", &[("project", p)]),
                    None => tr("+ New file").to_string(),
                };
                if widgets::button(ui, &label, true, true).clicked() {
                    open_new(app, project.clone());
                }
            }
            if let Some(p) = &project
                && widgets::button(ui, tr("Copy project link"), false, true).clicked()
            {
                app.clipboard_set_text(&format!("{}/p/{}", me.site(), slug(p)));
                app.toast(tr("Project link copied"));
            }
            widgets::text_input(ui, Id::unique("team_search"), &mut app.ui.team.query, 200.0, tr("Search files"));
        });
    });
    ui.add_space(4.0);
    let tabs = [trf("Current {n}", &[("n", &now_n)]), trf("Archive {n}", &[("n", &archived_n)])];
    let labels: Vec<&str> = tabs.iter().map(String::as_str).collect();
    ui.allocate_ui(vec2(260.0, widgets::FIELD_H), |ui| {
        if let Some(i) = widgets::segmented_text(ui, &labels, usize::from(archive)) {
            app.ui.team.archive = i == 1;
        }
    });
    if let Some(why) = app.ui.team.files_error.clone() {
        widgets::label(ui, &why, t.danger);
    }
    ui.add_space(6.0);
    let last = app.ui.team.last_project.clone().or(me.last_project.clone());
    egui::ScrollArea::vertical().id_salt("team_files").auto_shrink([false, false]).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        let shown: Vec<File> = files.iter().filter(|f| in_view(f) && matches(f)).cloned().collect();
        if shown.iter().all(|f| f.archived != archive) {
            ui.add_space(12.0);
            let empty = if !query.is_empty() {
                trf("Nothing matches “{query}”.", &[("query", &app.ui.team.query.trim())])
            } else if archive {
                tr("Nothing archived here.").to_string()
            } else {
                tr("No files here yet.").to_string()
            };
            widgets::label(ui, &empty, t.text_secondary);
            return;
        }
        match &view {
            View::All => {
                for (project, list) in projects(&shown, archive, last.as_deref()) {
                    let first = project.is_some() && project.as_deref() == last.as_deref();
                    project_row(app, ui, t, project.as_deref(), &list, first && !archive, edit && !archive);
                }
            }
            View::Project(_) => {
                let mut list: Vec<&File> = shown.iter().filter(|f| f.archived == archive).collect();
                list.sort_by(|a, b| b.changed.total_cmp(&a.changed));
                ui.add_space(14.0);
                grid(app, ui, t, &list, None);
            }
        }
        ui.add_space(32.0);
    });
}

/// A text button that reads as a link.
fn link_button(ui: &mut Ui, t: &Tokens, label: &str) -> bool {
    let resp = ui.add(egui::Label::new(egui::RichText::new(label).font(regular(12.0)).color(t.text_secondary)).sense(Sense::click()));
    a11y::button(&resp, label);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}

/// One project: its name (to its own view), its count and who is in it, then its newest files.
#[allow(clippy::too_many_arguments)]
fn project_row(app: &mut FigApp, ui: &mut Ui, t: &Tokens, project: Option<&str>, files: &[&File], last: bool, edit: bool) {
    ui.add_space(22.0);
    let key = project.unwrap_or_default().to_string();
    let open_row = app.ui.team.open_rows.contains(&key);
    let people: u64 = files.iter().map(|f| f.people).sum();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let name = project.unwrap_or(tr("No project"));
        let resp = ui.add(egui::Label::new(egui::RichText::new(format!("{name}  ›")).font(semibold(15.0)).color(t.text)).sense(Sense::click()));
        a11y::button(&resp, name);
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if resp.clicked() {
            app.ui.team.view = View::Project(project.map(str::to_string));
        }
        widgets::label(ui, &trn("{n} files", files.len(), &[]), t.text_secondary);
        if people > 0 {
            ui.label(egui::RichText::new(trn("{n} in it now", people as usize, &[])).font(semibold(11.0)).color(t.accent_text));
        }
        if last {
            ui.label(egui::RichText::new(tr("Last opened")).font(semibold(11.0)).color(t.accent_text).background_color(t.selected_row));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if edit && widgets::button(ui, tr("+ New file"), false, true).clicked() {
                open_new(app, project.map(str::to_string));
            }
            if open_row && widgets::button(ui, tr("Show less"), false, true).clicked() {
                app.ui.team.open_rows.remove(&key);
            }
        });
    });
    ui.add_space(10.0);
    grid(app, ui, t, files, Some(&key));
}

/// Cards for `files`, as many a row as fit; with `fold` (a project's row) and more files than a
/// row holds, the last place is a "+N more" tile that shows them all.
fn grid(app: &mut FigApp, ui: &mut Ui, t: &Tokens, files: &[&File], fold: Option<&str>) {
    let w = ui.available_width();
    let cols = (((w + GAP) / (CARD_MIN + GAP)).floor() as usize).clamp(1, MAX_COLS);
    let card_w = (w - GAP * (cols as f32 - 1.0)) / cols as f32;
    let thumb_h = (card_w * 10.0 / 16.0).round();
    let card_h = thumb_h + CARD_TEXT;
    let open_row = fold.is_none_or(|k| app.ui.team.open_rows.contains(k));
    let (shown, more) = if !open_row && files.len() > cols { (cols - 1, files.len() - (cols - 1)) } else { (files.len(), 0) };
    let cells = shown + usize::from(more > 0);
    let rows = cells.div_ceil(cols).max(1);
    let height = rows as f32 * card_h + (rows - 1) as f32 * ROW_GAP;
    let (rect, _) = ui.allocate_exact_size(vec2(w, height), Sense::hover());
    let cell = |i: usize| {
        let (row, col) = (i / cols, i % cols);
        Rect::from_min_size(pos2(rect.min.x + col as f32 * (card_w + GAP), rect.min.y + row as f32 * (card_h + ROW_GAP)), vec2(card_w, card_h))
    };
    for (i, f) in files.iter().take(shown).enumerate() {
        card(app, ui, t, cell(i), thumb_h, f);
    }
    if more > 0
        && let Some(key) = fold
        && more_tile(app, ui, t, cell(shown), thumb_h, &files[shown..])
    {
        app.ui.team.open_rows.insert(key.to_string());
    }
}

/// Draw `texture` to fit inside `r`, centred.
fn paint_fit(ui: &Ui, texture: &egui::TextureHandle, r: Rect) {
    let size = texture.size_vec2();
    if size.x <= 0.0 || size.y <= 0.0 {
        return;
    }
    let fit = (r.width() / size.x).min(r.height() / size.y);
    let image = Rect::from_center_size(r.center(), size * fit);
    ui.painter().image(texture.id(), image, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
}

/// A file: its preview, name and detail. A click opens it; its "…" (and a right-click) has its
/// menu.
fn card(app: &mut FigApp, ui: &mut Ui, t: &Tokens, r: Rect, thumb_h: f32, f: &File) {
    want_preview(app, f);
    let id = Id::unique(("team_card", &f.id));
    let resp = ui.interact(r, id, Sense::click());
    let said = detail(f);
    a11y::button(&resp, &format!("{}, {said}", f.title));
    let thumb = Rect::from_min_size(r.min, vec2(r.width(), thumb_h));
    let radius = CornerRadius::same(8);
    match picture(app, &f.id) {
        Some(texture) => {
            ui.painter().rect_filled(thumb, radius, PAGE);
            paint_fit(ui, &texture, thumb.shrink(1.0));
        }
        None => {
            ui.painter().rect_filled(thumb, radius, t.field);
            icons::paint(ui.painter(), Rect::from_center_size(thumb.center(), vec2(22.0, 22.0)), Icon::Frame, t.icon_secondary);
        }
    }
    let more = Rect::from_min_size(pos2(thumb.max.x - 32.0, thumb.min.y + 6.0), vec2(26.0, 26.0));
    let mresp = ui.interact(more, id.with("more"), Sense::click());
    let menu_label = trf("Actions for {name}", &[("name", &f.title)]);
    a11y::menu_button(&mresp, &menu_label, a11y::menu_open(&mresp));
    let hovered = resp.hovered() || mresp.hovered();
    ui.painter().rect_stroke(thumb, radius, Stroke::new(1.0, if hovered { t.accent } else { t.border }), StrokeKind::Inside);
    if f.private {
        let label = tr("Private");
        let w = ui.painter().layout_no_wrap(label.to_string(), semibold(10.0), t.text).size().x + 30.0;
        let pill = Rect::from_min_size(pos2(thumb.min.x + 6.0, thumb.min.y + 6.0), vec2(w, 20.0));
        ui.painter().rect_filled(pill, CornerRadius::same(10), Color32::from_black_alpha(215));
        icons::paint(ui.painter(), Rect::from_min_size(pos2(pill.min.x + 6.0, pill.center().y - 6.0), vec2(12.0, 12.0)), Icon::Lock, Color32::WHITE);
        ui.painter().text(pos2(pill.min.x + 22.0, pill.center().y), Align2::LEFT_CENTER, label, semibold(10.0), Color32::WHITE);
    }
    if hovered || a11y::menu_open(&mresp) {
        ui.painter().rect_filled(more, CornerRadius::same(5), if mresp.hovered() { t.pressed } else { Color32::from_black_alpha(200) });
        icons::paint(ui.painter(), widgets::icon_glyph_rect(more), Icon::Dots, Color32::WHITE);
    }
    crate::right::menu_popup(&mresp).width(230.0).show(|ui| file_menu(app, ui, f));
    crate::right::context_popup(&resp).show(|ui| file_menu(app, ui, f));
    let (x, w) = (r.min.x + 2.0, r.width() - 4.0);
    let name = widgets::elide_font(ui, &f.title, w, semibold(12.0));
    ui.painter().text(pos2(x, thumb.max.y + 15.0), Align2::LEFT_CENTER, name, semibold(12.0), t.text);
    let line = widgets::elide_font(ui, &said, w, regular(11.0));
    ui.painter().text(pos2(x, thumb.max.y + 32.0), Align2::LEFT_CENTER, line, regular(11.0), t.text_secondary);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if resp.clicked() {
        open(app, f);
    }
}

/// The last place of a folded row: the next pictures stacked, "+N", "more".
fn more_tile(app: &mut FigApp, ui: &mut Ui, t: &Tokens, r: Rect, thumb_h: f32, rest: &[&File]) -> bool {
    let tile = Rect::from_min_size(r.min, vec2(r.width(), thumb_h));
    let resp = ui.interact(tile, Id::unique(("team_more", rest.first().map(|f| f.id.as_str()))), Sense::click());
    let label = trn("Show {n} more files", rest.len(), &[]);
    a11y::button(&resp, &label);
    ui.painter().rect_filled(tile, CornerRadius::same(8), t.field);
    ui.painter().rect_stroke(tile, CornerRadius::same(8), Stroke::new(1.0, if resp.hovered() { t.accent } else { t.border }), StrokeKind::Inside);
    let stack: Vec<&File> = rest.iter().take(3).copied().collect();
    let (sw, sh) = (56.0, 35.0);
    let total = sw + (stack.len().saturating_sub(1)) as f32 * 42.0;
    let mut x = tile.center().x - total / 2.0;
    let y = tile.center().y - 34.0;
    for f in stack {
        want_preview(app, f);
        let s = Rect::from_min_size(pos2(x, y), vec2(sw, sh));
        ui.painter().rect_filled(s.expand(2.0), CornerRadius::same(5), t.field);
        ui.painter().rect_filled(s, CornerRadius::same(4), PAGE);
        if let Some(texture) = picture(app, &f.id) {
            paint_fit(ui, &texture, s);
        }
        x += 42.0;
    }
    ui.painter().text(pos2(tile.center().x, tile.center().y + 14.0), Align2::CENTER_CENTER, format!("+{}", rest.len()), semibold(20.0), t.text);
    ui.painter().text(pos2(tile.center().x, tile.center().y + 36.0), Align2::CENTER_CENTER, tr("show more"), semibold(11.0), t.text_secondary);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}

/// A file's menu: open, its link, and what the member's rights allow.
fn file_menu(app: &mut FigApp, ui: &mut Ui, f: &File) {
    let me = app.ui.team.me.clone().unwrap_or_default();
    let item = |ui: &mut Ui, label: &str| crate::right::menu_item(ui, label, "");
    if item(ui, tr("Open")) {
        open(app, f);
        ui.close();
    }
    if !f.link.is_empty() && item(ui, tr("Copy link")) {
        app.clipboard_set_text(&f.link);
        app.toast(tr("Link copied: it opens the file for everyone invited, with their own rights"));
        ui.close();
    }
    if !cfg!(target_arch = "wasm32") && !f.link.is_empty() && item(ui, tr("Open in the browser")) {
        app.services.open_url(&f.link);
        ui.close();
    }
    if !me.can_edit() {
        return;
    }
    widgets::separator(ui);
    if f.private {
        if item(ui, tr("Share with the team")) {
            post(app, "private", json!({"id": f.id, "private": false}), trf("{name} is the team's again", &[("name", &f.title)]));
            ui.close();
        }
    } else if me.admin && item(ui, tr("Make private")) {
        post(app, "private", json!({"id": f.id, "private": true}), trf("Only you see {name} now", &[("name", &f.title)]));
        ui.close();
    }
    if f.archived {
        if item(ui, tr("Restore")) {
            post(app, "archive", json!({"id": f.id, "archived": false}), trf("{name} is back in its project", &[("name", &f.title)]));
            ui.close();
        }
    } else if item(ui, tr("Archive")) {
        post(app, "archive", json!({"id": f.id, "archived": true}), trf("{name} is in the archive", &[("name", &f.title)]));
        ui.close();
    }
    widgets::separator(ui);
    let rename = |focus_project: bool| Rename {
        id: f.id.clone(),
        project: f.project.clone().unwrap_or_default(),
        title: f.title.clone(),
        focus_project,
        focus: true,
    };
    if item(ui, tr("Rename…")) {
        app.ui.team.rename = Some(rename(false));
        ui.close();
    }
    if item(ui, tr("Move to project…")) {
        app.ui.team.rename = Some(rename(true));
        ui.close();
    }
}

/// While a file opens from here: its preview, its name and "Opening…" (or why it failed).
fn opening(app: &mut FigApp, ui: &mut Ui, area: Rect, t: &Tokens) -> bool {
    let Some(op) = app.ui.team.opening.clone() else { return false };
    let failed = match app.session.live.get(op.session).map(|l| &l.status) {
        Some(Status::Failed { reason }) => Some(crate::live::failure_text(reason).into_owned()),
        None => Some(String::new()),
        _ => None,
    };
    let file = app.ui.team.files.iter().find(|f| f.id == op.id).cloned().unwrap_or_default();
    let w = 440.0_f32.min(area.width() - 32.0).max(200.0);
    let pic_h = (w * 10.0 / 16.0).round();
    let top = (area.center().y - (pic_h + 190.0) / 2.0).max(area.min.y);
    let b = Rect::from_min_max(pos2(area.center().x - w / 2.0, top), pos2(area.center().x + w / 2.0, area.max.y));
    let project = file.project.clone();
    ui.scope_builder(egui::UiBuilder::new().max_rect(b).layout(egui::Layout::top_down(egui::Align::Min)), |ui| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
        ui.spacing_mut().item_spacing.y = 8.0;
        let (pr, _) = ui.allocate_exact_size(vec2(w, pic_h), Sense::hover());
        match picture(app, &op.id) {
            Some(texture) => {
                ui.painter().rect_filled(pr, CornerRadius::same(10), PAGE);
                paint_fit(ui, &texture, pr.shrink(1.0));
            }
            None => {
                ui.painter().rect_filled(pr, CornerRadius::same(10), t.field);
            }
        }
        ui.painter().rect_stroke(pr, CornerRadius::same(10), Stroke::new(1.0, t.border), StrokeKind::Inside);
        ui.add_space(4.0);
        if let Some(p) = &project {
            widgets::label(ui, p, t.text_secondary);
        }
        ui.label(egui::RichText::new(if file.title.is_empty() { tr("File") } else { &file.title }).font(semibold(18.0)).color(t.text));
        match &failed {
            Some(why) => {
                let text = if why.is_empty() { tr("The file couldn't be opened.").to_string() } else { why.clone() };
                widgets::label(ui, &text, t.danger);
                ui.horizontal(|ui| {
                    if widgets::button(ui, tr("Try again"), true, true).clicked() {
                        stop_opening(app);
                        open(app, &file);
                    }
                    if widgets::button(ui, tr("Back"), false, true).clicked() {
                        stop_opening(app);
                    }
                });
            }
            None => {
                let (bar, _) = ui.allocate_exact_size(vec2(w, 4.0), Sense::hover());
                ui.painter().rect_filled(bar, CornerRadius::same(2), t.field);
                let time = ui.input(|i| i.time);
                let phase = ((time % 1.3) / 1.3) as f32;
                let seg = w * 0.35;
                let x0 = bar.min.x - seg + phase * (w + seg);
                let moving = Rect::from_min_max(pos2(x0.max(bar.min.x), bar.min.y), pos2((x0 + seg).min(bar.max.x), bar.max.y));
                if moving.width() > 0.0 {
                    ui.painter().rect_filled(moving, CornerRadius::same(2), t.accent);
                }
                ui.ctx().request_repaint();
                widgets::label(ui, tr("Opening…"), t.text);
                widgets::label(ui, tr("FigCraft loads the whole file before it shows it. Large files take up to 20 seconds."), t.text_secondary);
                let back = match &project {
                    Some(p) => trf("← Back to {project}", &[("project", p)]),
                    None => tr("← Back").to_string(),
                };
                if widgets::button(ui, &back, false, true).clicked() {
                    stop_opening(app);
                }
            }
        }
    });
    true
}

// ---- dialogs ----------------------------------------------------------------------------------

/// The New file and Rename or move dialogs.
pub fn dialogs(app: &mut FigApp, ctx: &egui::Context) {
    new_file_dialog(app, ctx);
    rename_dialog(app, ctx);
}

/// The projects to pick from: the current ones, newest first.
fn project_names(app: &FigApp) -> Vec<String> {
    projects(&app.ui.team.files, false, None).into_iter().filter_map(|(p, _)| p).collect()
}

/// A project picker: a button with the project, its menu the projects and "New project…";
/// `typing`: a new project's name is being typed.
fn project_picker(ui: &mut Ui, projects: &[String], project: &mut String, typing: &mut bool, focus: bool) {
    let shown = if *typing {
        tr("New project…").to_string()
    } else if project.trim().is_empty() {
        tr("No project").to_string()
    } else {
        project.clone()
    };
    let b = widgets::button(ui, &format!("{shown}      "), false, true);
    let chevron = Rect::from_min_size(pos2(b.rect.max.x - 22.0, b.rect.center().y - 6.0), vec2(12.0, 12.0));
    icons::paint(ui.painter(), chevron, Icon::Chevron, Tokens::get(ui.ctx()).icon_secondary);
    crate::right::menu_popup(&b).width(220.0).show(|ui| {
        for p in projects {
            if crate::right::menu_item(ui, p, "") {
                *project = p.clone();
                *typing = false;
                ui.close();
            }
        }
        if crate::right::menu_item(ui, tr("No project"), "") {
            project.clear();
            *typing = false;
            ui.close();
        }
        widgets::separator(ui);
        if crate::right::menu_item(ui, tr("New project…"), "") {
            project.clear();
            *typing = true;
            ui.close();
        }
    });
    if *typing {
        let resp = widgets::text_input(ui, Id::unique("team_project_name"), project, 380.0, tr("Name of the new project"));
        if focus {
            resp.request_focus();
        }
    }
}

fn new_file_dialog(app: &mut FigApp, ctx: &egui::Context) {
    let Some(mut nf) = app.ui.team.new_file.take() else { return };
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        return;
    }
    let t = Tokens::get(ctx);
    let names = project_names(app);
    let (mut open, mut go, mut cancel) = (true, false, false);
    crate::dialogs::window(tr("New file"), ctx).id(Id::unique("team_new_file")).open(&mut open).show(ctx, |ui| {
        ui.set_width(380.0);
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
        ui.spacing_mut().item_spacing.y = 8.0;
        widgets::label(ui, tr("Name"), t.text_secondary);
        let resp = widgets::text_input(ui, Id::unique("team_new_name"), &mut nf.name, 380.0, tr("Name of the file"));
        if nf.focus {
            resp.request_focus();
            nf.focus = false;
        }
        go |= resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        widgets::label(ui, tr("Project"), t.text_secondary);
        project_picker(ui, &names, &mut nf.project, &mut nf.new_project, false);
        widgets::label(ui, tr("Kind"), t.text_secondary);
        ui.allocate_ui(vec2(380.0, widgets::FIELD_H), |ui| {
            if let Some(i) = widgets::segmented_text(ui, &[tr("Design"), tr("Board")], usize::from(nf.board)) {
                nf.board = i == 1;
            }
        });
        if widgets::checkbox(ui, nf.private, tr("Private: only you see and open it")) {
            nf.private = !nf.private;
        }
        let full = full_name(&nf.project, if nf.name.trim().is_empty() { tr("Name") } else { &nf.name });
        let note = if nf.private {
            trf("It goes on the team's server at once as “{name}”, only for you.", &[("name", &full)])
        } else {
            trf("It goes on the team's server at once as “{name}”, for everyone in the team.", &[("name", &full)])
        };
        widgets::label(ui, &note, t.text_secondary);
        ui.horizontal(|ui| {
            go |= widgets::button(ui, tr("Create"), true, !nf.name.trim().is_empty()).clicked();
            cancel = widgets::button(ui, tr("Cancel"), false, true).clicked();
        });
    });
    if go && !nf.name.trim().is_empty() {
        create(app, &nf);
    } else if open && !cancel {
        app.ui.team.new_file = Some(nf);
    }
}

fn rename_dialog(app: &mut FigApp, ctx: &egui::Context) {
    let Some(mut rn) = app.ui.team.rename.take() else { return };
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        return;
    }
    let t = Tokens::get(ctx);
    let names = project_names(app);
    let mut typing = !rn.project.trim().is_empty() && !names.contains(&rn.project);
    let (mut open, mut go, mut cancel) = (true, false, false);
    let title = if rn.focus_project { tr("Move to project") } else { tr("Rename") };
    crate::dialogs::window(title, ctx).id(Id::unique("team_rename")).open(&mut open).show(ctx, |ui| {
        ui.set_width(380.0);
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
        ui.spacing_mut().item_spacing.y = 8.0;
        widgets::label(ui, tr("Project"), t.text_secondary);
        project_picker(ui, &names, &mut rn.project, &mut typing, false);
        widgets::label(ui, tr("Name"), t.text_secondary);
        let resp = widgets::text_input(ui, Id::unique("team_rename_title"), &mut rn.title, 380.0, tr("Name of the file"));
        if rn.focus && !rn.focus_project {
            resp.request_focus();
        }
        rn.focus = false;
        go |= resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        let full = full_name(&rn.project, &rn.title);
        widgets::label(ui, &trf("On the server: “{name}”", &[("name", &full)]), t.text_secondary);
        ui.horizontal(|ui| {
            go |= widgets::button(ui, tr("Save"), true, !rn.title.trim().is_empty()).clicked();
            cancel = widgets::button(ui, tr("Cancel"), false, true).clicked();
        });
    });
    if go && !rn.title.trim().is_empty() {
        let name = full_name(&rn.project, &rn.title);
        post(app, "rename", json!({"id": rn.id, "name": name}), trf("Renamed to {name}", &[("name", &name)]));
    } else if open && !cancel {
        app.ui.team.rename = Some(rn);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_directory_sits_beside_the_server_address() {
        assert_eq!(base("wss://board.example/ws/").as_deref(), Some("https://board.example/ws/board/"));
        assert_eq!(base("wss://board.example/d/abc/").as_deref(), Some("https://board.example/d/abc/board/"));
        assert_eq!(base("ws://localhost:8080/ws").as_deref(), Some("http://localhost:8080/ws/board/"));
        assert_eq!(base("https://board.example/"), None, "not a server address");
        assert_eq!(base(""), None);
    }

    #[test]
    fn project_slugs_match_the_gateway() {
        assert_eq!(slug("Small Spaces"), "small-spaces");
        assert_eq!(slug("Größe & Übung"), "groesse-uebung");
        assert_eq!(slug("···"), "projekt");
    }

    #[test]
    fn the_project_opened_last_comes_first_and_files_without_one_last() {
        let file =
            |id: &str, project: Option<&str>, changed: f64| File { id: id.into(), project: project.map(str::to_string), changed, ..File::default() };
        let files = vec![file("1", Some("Hike"), 10.0), file("2", None, 50.0), file("3", Some("Small"), 40.0), file("4", Some("Hike"), 20.0)];
        let order: Vec<Option<String>> = projects(&files, false, None).into_iter().map(|(p, _)| p).collect();
        assert_eq!(order, vec![Some("Small".into()), Some("Hike".into()), None]);
        let order: Vec<Option<String>> = projects(&files, false, Some("Hike")).into_iter().map(|(p, _)| p).collect();
        assert_eq!(order.first(), Some(&Some("Hike".into())));
        let hike = projects(&files, false, None).into_iter().find(|(p, _)| p.as_deref() == Some("Hike")).map(|(_, l)| l).unwrap_or_default();
        assert!(hike.first().map(|f| f.id.as_str()) == Some("4"), "newest file first");
    }
}
