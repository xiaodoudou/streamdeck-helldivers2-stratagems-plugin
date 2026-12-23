//! Loadout tracking on top of the row reader: confirmation across scans, slot ownership,
//! and the key sequences that call stratagems in.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::capture::{Captured, GameWindow, Grabber, Source, game_in_focus, locate};
use crate::curve::{Flattener, GAME_SCALE_AT_ONE, Warp};
use crate::data::Data;
use crate::game_settings::{GameHud, GameKeys, Watcher};
use crate::img::Img;
use crate::input;
pub use crate::matcher::Badge;
use crate::matcher::{Card, Matcher, Row, card_box, hud_scale_box, menu_box};
pub use crate::status::Status;

const UNSURE_FACTOR: u32 = 3; // a lookalike-close reading must top its slot this many times longer
const MENU_TAP_MS: u64 = 60; // shorter taps of the menu key have been missed by the game
// Reading the menu the plugin opens: the screen is read every MENU_POLL until the menu has settled (see
// menu_settled), a menu that has not opened is looked at once more MENU_LATE later, and closing it is checked every
// MENU_POLL for MENU_CLOSE_CHECK before the menu key is pressed again.
const MENU_POLL: Duration = Duration::from_millis(25);
const MENU_STILL_OPEN: Duration = Duration::from_millis(150); // a menu closing after a code is gone by then
const MENU_LATE: Duration = Duration::from_millis(250);
const MENU_CLOSE_CHECK: Duration = Duration::from_millis(400);
const MENU_OPEN_ROWS: usize = 4; // the open menu lists Reinforce, SoS Beacon and Resupply plus the loadout

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub auto_scan: bool,
    pub auto_menu_scan: bool, // open the stratagem menu once when a mission starts, to read the loadout
    pub scan_period: f64,
    pub confirm_scans: u32,
    pub read_game_settings: bool, // the HUD's scale and curve and the resolution come from the game's settings files
    pub icon_scale: f64,          // the HUD scale set by hand: the game's HUD Scale / GAME_SCALE_AT_ONE
    pub resolution: String,       // "auto" (the game window's size) or "WIDTHxHEIGHT", for when the window can't be measured
    pub hud_curve: String,        // the game's HUD curve set by hand, 0 to 1 ("auto", of an earlier build: none)
    pub process_name: String,
    pub menu_key: String,
    pub menu_mode: String,
    pub up: String,
    pub down: String,
    pub left: String,
    pub right: String,
    pub throw_key: String,
    pub auto_throw: bool, // a slot key, or a Setup key of one stratagem, throws it after the code (one of several always does)
    pub menu_open_delay_ms: u64,
    pub scan_open_wait_ms: u64,
    pub key_hold_ms: u64,
    pub key_delay_ms: u64,
    pub cooldown_seconds: bool, // a cooling key shows the seconds left in its title
    pub no_cooldown_lock: bool, // a slot key types its code whatever its status: the game decides
}

impl Default for Config {
    fn default() -> Self {
        Config {
            auto_scan: true,
            auto_menu_scan: true,
            scan_period: 0.15,
            confirm_scans: 2,
            read_game_settings: true,
            icon_scale: 1.0,
            resolution: "auto".into(),
            hud_curve: "auto".into(),
            process_name: "helldivers2.exe".into(),
            menu_key: "lctrl".into(),
            menu_mode: "hold".into(),
            up: "w".into(),
            down: "s".into(),
            left: "a".into(),
            right: "d".into(),
            throw_key: String::new(),
            auto_throw: false,
            menu_open_delay_ms: 120,
            scan_open_wait_ms: 350,
            key_hold_ms: 35,
            key_delay_ms: 40,
            cooldown_seconds: true,
            no_cooldown_lock: false,
        }
    }
}

impl Config {
    /// Parse leniently: anything missing or invalid falls back to its default.
    pub fn from_json(v: &serde_json::Value) -> Config {
        let d = Config::default();
        let mut c: Config = serde_json::from_value(v.clone()).unwrap_or_default();
        c.scan_period = if c.scan_period.is_finite() { c.scan_period.clamp(0.1, 60.0) } else { d.scan_period };
        c.confirm_scans = c.confirm_scans.clamp(1, 10);
        c.icon_scale = if c.icon_scale.is_finite() { c.icon_scale.clamp(0.5, 2.0) } else { 1.0 };
        for (field, fallback) in
            [(&mut c.menu_key, &d.menu_key), (&mut c.up, &d.up), (&mut c.down, &d.down), (&mut c.left, &d.left), (&mut c.right, &d.right)]
        {
            if !input::valid(field) {
                *field = fallback.clone();
            }
        }
        if !c.throw_key.is_empty() && !input::valid(&c.throw_key) {
            c.throw_key.clear();
        }
        // before 0.5.2, setting a throw key was what made the keys throw: a configuration of then keeps doing so
        if v.get("auto_throw").and_then(serde_json::Value::as_bool).is_none() {
            c.auto_throw = !c.throw_key.is_empty();
        }
        if c.menu_mode != "toggle" {
            c.menu_mode = "hold".into();
        }
        c.resolution = c.resolution.trim().to_lowercase().replace(' ', "");
        if c.game_size().is_none() {
            c.resolution = "auto".into();
        }
        c.hud_curve = c.hud_curve.trim().to_lowercase();
        if c.curve_set().is_none() {
            c.hud_curve = "auto".into();
        }
        c.process_name = c.process_name.to_lowercase();
        c
    }

    /// These settings with the key bindings the game has, when its settings are followed: each one found replaces
    /// the one set by hand.
    pub fn with_game_keys(mut self, keys: Option<&GameKeys>) -> Config {
        let Some(k) = keys.filter(|_| self.read_game_settings) else { return self };
        for (ours, game) in [
            (&mut self.menu_key, &k.menu_key),
            (&mut self.menu_mode, &k.menu_mode),
            (&mut self.up, &k.up),
            (&mut self.down, &k.down),
            (&mut self.left, &k.left),
            (&mut self.right, &k.right),
            (&mut self.throw_key, &k.throw_key),
        ] {
            if let Some(v) = game {
                *ours = v.clone();
            }
        }
        self
    }

    /// The HUD curve set by hand, if any: 0 to 1.
    pub fn curve_set(&self) -> Option<f64> {
        self.hud_curve.parse::<f64>().ok().filter(|c| (0.0..=1.0).contains(c))
    }

    /// The game's size set by hand, if any: "2560x1440", within 640x360 and 7680x4320.
    pub fn game_size(&self) -> Option<(usize, usize)> {
        let (w, h) = self.resolution.split_once('x')?;
        let (w, h): (usize, usize) = (w.parse().ok()?, h.parse().ok()?);
        ((640..=7680).contains(&w) && (360..=4320).contains(&h)).then_some((w, h))
    }
}

struct Slot {
    index: usize,
    score: f32,
    sure: bool,
    status: Status,
    next: Option<(Status, u32)>, // a status change waiting to be seen again
    fill: f32,                   // game progress fill when last seen (cooldown: from the bottom; active: from the top)
    fill_at: Instant,
    rate: Option<f32>,        // measured cooldown fill drain per second
    cooldown_s: f32,          // wiki cooldown, the drain rate until one is measured
    assumed: Option<Instant>, // shown active after a call-in, not yet confirmed on screen
    badge: Option<Badge>,
    challenger: Option<(usize, u32)>, // a different stratagem read here, and for how many scans in a row
    cooldown_from: Option<Instant>,   // when a cooldown was seen starting full, to learn its real length
    seen_at: Instant,                 // last time its row was on screen
    ends: Option<(Instant, Instant)>, // the cooldown's end as bounded by the timers read on screen
    prefilled: bool,                  // read from the loadout screen, not yet seen in a mission (see Engine::prefill)
    code_read: Option<(String, u32)>, // the code last read on the open menu, and how many times in a row
    code: Option<String>,             // the code the key types, once a read was confirmed (see note_code)
    lands: Option<Instant>,           // on its way, seen past "Activating": when the pod is due (see Engine::update)
}

const TAKEOVER_SCANS: u32 = 4; // sure readings of another stratagem in a row before it takes a slot
const OVERLAID_FILL: f32 = 0.15; // fill share above which a row's icon is under the game's overlay (clean icons read <= 0.09)
const CODE_CONFIRM: u32 = 3; // readings of the same code in a row before the key types it
const MIN_CODE: usize = 3; // arrows of the shortest code (Orbital Precision Strike): fewer is a read cut short

/// The code a key types for a stratagem whose arrows read `read` on the open menu, `codes` being the catalog's (its
/// main code first); None: the catalog's main code. The reader may stop an arrow early or catch a stray one past the
/// code's end, so a read fitting one catalog code (either starts with the other) gets that code: which of SSSD
/// Delivery's two codes the mission gives, say. A read fitting none is a code the catalog doesn't know, taken as read,
/// unless it reached the capture's edge (CODE_READ arrows), where it may go on, or is too short to be a code.
pub fn code_from_read(read: &str, codes: &[&str]) -> Option<String> {
    if codes.contains(&read) {
        return Some(read.to_string());
    }
    let fitting: Vec<&str> = codes.iter().copied().filter(|c| c.starts_with(read) || read.starts_with(c)).collect();
    match fitting[..] {
        [one] => Some(one.to_string()),
        [] if (MIN_CODE..crate::status::CODE_READ).contains(&read.len()) => Some(read.to_string()),
        _ => None, // fits several (cut short before they part), or can't be trusted
    }
}

const ASSUMED_FOR: f32 = 6.0; // seconds an unconfirmed call-in keeps the key active
const UNSEEN_GRACE: f32 = 20.0; // seconds past the estimated end before an unseen cooldown is taken as over
// The closed HUD drops a row once its call-in has landed and only brings it back when ready again,
// so an in-flight row gone this long (HUD still up) means its cooldown has started, once it has shown "Inbound" or
// "Impact" and the Inbound timer has run out. A row seen only "Activating" also leaves the HUD while the ball is
// thrown and flying, until the beacon lands and "Inbound" shows: gone, it is taken as landed only after
// ACTIVATING_GONE, for a call-in whose Inbound line was never read.
const ACTIVE_GONE: Duration = Duration::from_millis(1500);
const ACTIVATING_GONE: Duration = Duration::from_secs(15);
// The cooldown timer shows whole seconds, and whether it rounds the time left down or up is not known:
// "T-00:09" means 9 to 9 + TIMER_ROUNDING seconds left. The key counts down to the latest, never early.
const TIMER_ROUNDING: f32 = 1.0;
// A narrower bound on the end moving it less than this is not taken: every change of a view is a repaint.
const TIMER_STEP: Duration = Duration::from_millis(100);

/// What a key shows for one menu slot.
#[derive(Clone, Debug, PartialEq)]
pub struct SlotView {
    pub index: usize,
    pub status: Status,
    /// Progress fill to draw, rounded to 1/72 so repaints only happen when a key pixel row changes.
    pub fill: f32,
    /// The game's count badge, last time it was seen.
    pub badge: Option<Badge>,
    /// While cooling down: when it is expected to be ready.
    pub ready: Option<ReadyAt>,
    /// The code the key types, as the open menu showed it (see Slot::note_code); None: the catalog's.
    pub code: Option<String>,
    /// Only read from the loadout screen: the status is a guess, so a press is left for the game to refuse.
    pub prefilled: bool,
}

/// When a cooling slot is expected to be ready: as a timer read on screen says (`timed`, exact to the
/// second), or where the fill's drain reaches zero (an estimate). A moment rather than the time left,
/// so a view kept by the plugin stays right, and only changes when the estimate does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReadyAt {
    pub at: Instant,
    pub timed: bool,
}

impl Slot {
    fn new(r: &Row, cooldown_s: f32) -> Slot {
        let mut s = Slot {
            index: r.index,
            score: r.score,
            sure: r.sure,
            status: r.status,
            next: None,
            fill: 0.0,
            fill_at: Instant::now(),
            rate: None,
            cooldown_s,
            assumed: None,
            badge: r.badge.clone(),
            challenger: None,
            cooldown_from: None,
            seen_at: Instant::now(),
            ends: None,
            prefilled: false,
            code_read: None,
            code: None,
            lands: None,
        };
        s.observe_fill(r);
        s
    }

    /// A code read on the open menu. Read the same CODE_CONFIRM times in a row, it decides what the key types (see
    /// code_from_read), `codes` being the catalog's. Returns whether that changed.
    fn note_code(&mut self, read: &str, codes: &[&str]) -> bool {
        let n = match &self.code_read {
            Some((c, n)) if c == read => n + 1,
            _ => 1,
        };
        self.code_read = Some((read.to_string(), n));
        if n < CODE_CONFIRM {
            return false;
        }
        let code = code_from_read(read, codes).filter(|c| c != codes[0]); // the catalog's main code needs no telling
        let changed = code != self.code;
        self.code = code;
        changed
    }

    /// Record the fill just read; two cooldown readings a few seconds apart give the real drain rate
    /// (ship upgrades shorten cooldowns, so the wiki figure is only a fallback).
    fn observe_fill(&mut self, r: &Row) {
        let now = Instant::now();
        match self.status {
            Status::Cooldown if self.ends.is_some() => {} // the timer read on screen says more
            Status::Cooldown => {
                let dt = now.duration_since(self.fill_at).as_secs_f32();
                let drop = self.fill - r.fill_bottom;
                if dt >= 3.0 && drop > 0.0 && drop < 0.5 {
                    // ship upgrades shorten cooldowns, but not beyond these bounds of the wiki figure
                    let wiki = 1.0 / self.cooldown_s.max(1.0);
                    self.rate = Some((drop / dt).clamp(wiki * 0.5, wiki * 2.0));
                }
                if dt >= 3.0 || self.fill == 0.0 || r.fill_bottom > self.fill {
                    (self.fill, self.fill_at) = (r.fill_bottom, now);
                }
            }
            Status::Active => (self.fill, self.fill_at) = (r.fill_top, now),
            _ => (self.fill, self.fill_at) = (0.0, now),
        }
    }

    /// A cooldown timer read on screen, `secs` left. Each reading bounds the end (see TIMER_ROUNDING) and
    /// narrows the bounds kept so far: the shown second changing pins the end to within a scan. A reading
    /// that does not fit them starts afresh. The key counts down to the latest end, with the fill drawn
    /// reaching zero right then. Returns the cooldown's length when the reading tells it, which is only
    /// when the cooldown was seen starting. Time left / fill is no measure of it: an icon with large white
    /// parts looks the same under the game's cream fill, so its fill reads far too low (a Gunner FRV with
    /// 468 s of 480 left read as 63% covered, which made a 740 s cooldown of it); the length then stays the
    /// one learned earlier or the wiki's, and never below the time left.
    fn observe_timer(&mut self, secs: u32, now: Instant) -> Option<f32> {
        let lo = now + Duration::from_secs(secs as u64);
        let hi = lo + Duration::from_secs_f32(TIMER_ROUNDING);
        let (lo, hi) = match self.ends {
            Some((l, h)) if lo < h && l < hi => (l.max(lo), if h.duration_since(hi) >= TIMER_STEP { hi } else { h }),
            _ => (lo, hi),
        };
        self.ends = Some((lo, hi));
        let left = hi.duration_since(now).as_secs_f32();
        let length = self.cooldown_from.map(|start| (now.duration_since(start).as_secs_f32() + left).max(1.0));
        if let Some(s) = length {
            self.cooldown_s = s;
        }
        let total = self.cooldown_s.max(left).max(1.0);
        (self.fill, self.fill_at, self.rate) = (left / total, now, Some(1.0 / total));
        length
    }

    fn view(&self) -> SlotView {
        let mut v = self.view_state();
        // no uses left: the game drops the badge, and so do we
        v.badge = if v.status == Status::Unavailable { None } else { self.badge.clone() };
        v
    }

    fn view_state(&self) -> SlotView {
        let q = |f: f32| (f.clamp(0.0, 1.0) * 72.0).round() / 72.0;
        let v = |status, fill| SlotView {
            index: self.index,
            status,
            fill,
            badge: None,
            ready: None,
            code: self.code.clone(),
            prefilled: self.prefilled,
        };
        match self.status {
            Status::Cooldown => {
                // the end of a cooldown is a sliver too thin to measure, so without a timer the estimate
                // only draws the fill; the key unlocks when the game shows it ready, or long after the
                // estimated end if that moment went unseen. A timer read on screen gives the end itself.
                let rate = self.rate.unwrap_or(1.0 / self.cooldown_s.max(1.0));
                let since = self.fill_at.elapsed().as_secs_f32();
                // with no drain measured (an icon that stays covered), the cooldown's start beats the fill
                let (end, timed, grace) = match (self.ends, self.cooldown_from) {
                    (Some((_, hi)), _) => (hi, true, 0.0),
                    (None, Some(from)) if self.rate.is_none() => {
                        (from + Duration::from_secs_f32(self.cooldown_s.max(1.0)), false, UNSEEN_GRACE)
                    }
                    _ => (self.fill_at + Duration::from_secs_f32((self.fill / rate.max(1e-4)).max(0.0)), false, UNSEEN_GRACE),
                };
                if Instant::now() > end + Duration::from_secs_f32(grace) {
                    v(Status::Ready, 0.0)
                } else {
                    SlotView { ready: Some(ReadyAt { at: end, timed }), ..v(self.status, q(self.fill - rate * since).max(1.0 / 72.0)) }
                }
            }
            // a call-in the game never showed (refused, or typed into a vehicle) stops blocking the key
            Status::Active if self.assumed.is_some_and(|t| t.elapsed().as_secs_f32() > ASSUMED_FOR) => v(Status::Ready, 0.0),
            Status::Active => v(self.status, q(self.fill)),
            Status::Unavailable => v(self.status, 1.0),
            _ => v(self.status, 0.0),
        }
    }

    /// A status sticks once read on `need` scans with no other reading between; Unknown (no readable line) never counts.
    fn note(&mut self, st: Status, need: u32) -> bool {
        if st != Status::Unknown {
            self.assumed = None;
        }
        // nothing can be called in while cooling down, so a cooldown only ends ready: an icon covered in both reads
        // either way
        // a line that can't be read (fire behind the HUD) says nothing: it doesn't break a change being confirmed
        if st == Status::Unknown {
            return false;
        }
        if st == self.status || (self.status == Status::Cooldown && st == Status::Active) {
            self.next = None;
            return false;
        }
        let n = match self.next {
            Some((s, n)) if s == st => n + 1,
            _ => 1,
        };
        if n >= need {
            self.status = st;
            self.next = None;
            (self.fill, self.rate, self.ends) = (0.0, None, None);
            true
        } else {
            self.next = Some((st, n));
            false
        }
    }
}

pub struct Engine {
    pub matcher: Matcher,
    grabber: Grabber,
    slots: BTreeMap<usize, Slot>, // menu slot -> what it holds
    pending: HashMap<(usize, usize), u32>,
    layout: Option<(Vec<(usize, usize)>, u32)>, // the open menu last seen as (slot, stratagem), and scans in a row
    learned: HashMap<usize, f32>,               // stratagem -> cooldown seconds measured this session
    pub focused: bool,
    pub scan_ms: f64,
    pub last_error: Option<String>,       // why the last scan could not read the game
    pub menu_rows: Vec<usize>,            // rows seen by the last menu read: before the menu key, then after it
    pub menu_open_ms: Option<u64>,        // how long the last menu read kept the menu open, when it opened it
    pub source: Option<Source>,           // how the game's position was found in the last scan
    pub measured: Option<(usize, usize)>, // the game's size as found in the last scan, before any size set by hand
    pub read_from: Option<&'static str>,  // what the last scan captured: the game's window or the screen
    pub hidden_by: Option<String>,        // why the screen didn't show the menu column at the last scan
    pub last_rows: Option<(usize, f64)>,  // rows the last scan read, and the HUD scale it read at
    last_hud: Option<Instant>,            // last time any stratagem row was on screen
    card: Option<Card>,                   // the loadout card as last read, to be read the same once more
    card_seen: Option<Instant>,           // last time the loadout card was on screen
    chosen: Vec<Option<usize>>,           // the stratagems the player chose, from the last card confirmed (see chosen)
    pub hud_scale: Option<f64>,           // the HUD scale found on screen (see note_hud_scale)
    scale_seen: Option<f64>,              // the last single reading of it, waiting to be read again
    scale_tried: Option<Instant>,
    screen_tried: Option<Instant>, // when the screen was last compared with a window picture that read nothing
    settings: Watcher,             // the game's own HUD settings
    settings_read: Option<Instant>,
    flattener: Option<Flattener>, // the last curved column's sampling, kept while the warp and box stay
}

/// What the game is doing, as far as the screen tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GameState {
    Missing, // not running, or its window cannot be read
    Lobby,   // on screen, but no stratagem HUD: ship, menus, loading
    Mission, // the stratagem HUD is showing (Reinforce is always listed in a mission)
}

const HUD_GRACE: Duration = Duration::from_secs(3); // loading flickers and menus hide the HUD briefly
// Without the HUD this long, the mission is over: forget the loadout. Long enough to survive a map
// check or a death camera, which also hide it.
pub const LOBBY_RESET: Duration = Duration::from_secs(10);
// After the loadout screen, a mission is expected this long: the next stratagem HUD is that mission starting.
const MISSION_EXPECTED: Duration = Duration::from_secs(300);
// A loadout read on the loadout screen is kept this long with neither that screen nor the HUD in sight: the hellpod
// and the loading screen last under a minute, and past this the player left the lobby without a mission.
const CARD_KEPT: Duration = Duration::from_secs(120);
const SCALE_PERIOD: Duration = Duration::from_secs(1); // how often to look for the HUD at other scales while none is read
const SCREEN_CHECK_PERIOD: Duration = Duration::from_secs(1); // how often the screen is compared with a window picture reading nothing
const SCALE_AGREE: f64 = 0.015; // two readings this close are the same HUD scale
const SETTINGS_PERIOD: Duration = Duration::from_secs(2); // how often to look whether the game's settings file changed

static FIRING: Mutex<()> = Mutex::new(());

impl Engine {
    pub fn new(data: &Data) -> Result<Engine, String> {
        Ok(Engine {
            matcher: Matcher::load(data)?,
            grabber: Grabber::new(),
            slots: BTreeMap::new(),
            pending: HashMap::new(),
            layout: None,
            learned: HashMap::new(),
            focused: false,
            scan_ms: 0.0,
            last_error: None,
            menu_rows: Vec::new(),
            menu_open_ms: None,
            source: None,
            measured: None,
            read_from: None,
            hidden_by: None,
            last_rows: None,
            last_hud: None,
            card: None,
            card_seen: None,
            chosen: Vec::new(),
            hud_scale: None,
            scale_seen: None,
            scale_tried: None,
            screen_tried: None,
            settings: Watcher::default(),
            settings_read: None,
            flattener: None,
        })
    }

    /// What each menu slot shows, up to the last known slot; None = slot not read yet.
    pub fn loadout(&self) -> Vec<Option<SlotView>> {
        let len = self.slots.keys().next_back().map_or(0, |k| k + 1);
        (0..len).map(|k| self.slots.get(&k).map(Slot::view)).collect()
    }

    /// The stratagems the player chose on the loadout screen, in the order chosen (0: the first), from the last card
    /// read the same twice, None for a place empty or not read; empty when no card has been. They are kept once the card leaves the screen, until the next
    /// card, the game closing or a loadout screen left without a mission (see forget): a long look at the map takes
    /// the HUD away like the mission's end does. The Stratagem Setup key binds to these, so a stratagem a mission adds
    /// among them, even one the reader cannot place, does not move the loadout positions along.
    pub fn chosen(&self) -> Vec<Option<usize>> {
        self.chosen.clone()
    }

    /// Cooldown length: as last measured this session, otherwise the wiki figure.
    fn cooldown_s(&self, index: usize) -> f32 {
        if let Some(&s) = self.learned.get(&index) {
            return s;
        }
        let c = &self.matcher.catalog[index].cooldown;
        c.trim_end_matches('s').trim().parse().unwrap_or(180.0)
    }

    pub fn game_state(&self) -> GameState {
        if !self.focused {
            GameState::Missing
        } else if self.last_hud.is_some_and(|t| t.elapsed() < HUD_GRACE) {
            GameState::Mission
        } else {
            GameState::Lobby
        }
    }

    /// Right after calling a stratagem in: show it as active until the screen says otherwise.
    pub fn mark_called(&mut self, index: usize) -> bool {
        match self.slots.values_mut().find(|s| s.index == index) {
            // a prefilled slot stays as the loadout screen showed it: nothing on screen would ever end an assumed call-in
            Some(s) if s.status != Status::Active && !s.prefilled => {
                (s.status, s.next, s.fill, s.fill_at, s.ends) = (Status::Active, None, 0.0, Instant::now(), None);
                s.assumed = Some(Instant::now());
                s.lands = None; // a new call-in: not past "Activating" yet
                true
            }
            _ => false,
        }
    }

    pub fn clear(&mut self) {
        self.slots.clear();
        self.pending.clear();
        self.matcher.reset();
    }

    /// The game closed, or the loadout screen was left without a mission: clear the slots and forget what the player
    /// chose, which only the next loadout screen tells. The Clear key only clears: the loadout chosen still holds.
    pub fn forget(&mut self) {
        self.clear();
        self.chosen.clear();
    }

    /// Slots read in the mission, as opposed to those known only from the loadout screen.
    pub fn mission_slots(&self) -> usize {
        self.slots.values().filter(|s| !s.prefilled).count()
    }

    /// Read the player's card on the loadout screen and, once the same card has been read twice in a row, fill the
    /// slots with it (see `prefill`). Returns whether the loadout changed.
    pub fn read_card(&mut self, cfg: &Config) -> Result<bool, String> {
        let mut fg = locate(&cfg.process_name).ok_or("game not running")?;
        if let Some((w, h)) = cfg.game_size() {
            (fg.w, fg.h) = (w, h);
        }
        let (x0, y0, x1, y1) = card_box(fg.w, fg.h);
        let img: Img = self.grabber.grab_game(&fg, x0, y0, x1 - x0, y1 - y0)?;
        Ok(self.take_card(self.matcher.read_card(&img, fg.h, (x0, y0))))
    }

    /// A reading of the loadout card, None when it is not on screen. The card on screen means a mission is coming
    /// (see mission_expected); read the same twice in a row, it fills the slots. Returns whether the loadout changed.
    fn take_card(&mut self, card: Option<Card>) -> bool {
        if card.is_some() {
            self.card_seen = Some(Instant::now());
        }
        let again = card == self.card;
        self.card = card;
        let Some(card) = self.card.clone().filter(|_| again) else { return false };
        self.chosen = card.slots[card.loadout..].iter().map(|s| s.map(|(i, _)| i)).collect();
        self.prefill(&card)
    }

    /// The loadout screen was on screen within MISSION_EXPECTED: the next stratagem HUD (Reinforce, which the
    /// closed HUD always shows) is a mission starting, and the menu is worth opening as soon as the game lets it.
    pub fn mission_expected(&self) -> bool {
        self.card_seen.is_some_and(|t| t.elapsed() < MISSION_EXPECTED)
    }

    /// Before a mission, fill the slots with the stratagems of the loadout screen's card, in menu order, shown
    /// unavailable: nothing can be called in yet. The mission's first reading of a slot takes it over (see set_slot),
    /// and the open menu drops those it does not list (see scan_menu). Slots read in a mission are never touched.
    fn prefill(&mut self, card: &Card) -> bool {
        let want: Vec<(usize, usize)> = card.slots.iter().enumerate().filter_map(|(k, s)| s.map(|(index, _)| (k, index))).collect();
        if want.is_empty() || self.mission_slots() > 0 {
            return false;
        }
        let have: Vec<(usize, usize)> = self.slots.iter().map(|(&k, s)| (k, s.index)).collect();
        if have == want {
            return false;
        }
        self.slots.clear();
        self.pending.clear();
        for (k, index) in want {
            let row = Row {
                index,
                score: 0.0,
                sure: false,
                slot: k,
                status: Status::Unavailable,
                fill_bottom: 0.0,
                fill_top: 0.0,
                badge: None,
                timer: None,
                code: None,
                landed: false,
            };
            let mut s = Slot::new(&row, self.cooldown_s(index));
            s.prefilled = true;
            self.slots.insert(k, s);
        }
        true
    }

    /// The game window, only if it is the one receiving keyboard input.
    fn game_focused(cfg: &Config) -> Option<GameWindow> {
        locate(&cfg.process_name).filter(|_| game_in_focus(&cfg.process_name))
    }

    /// Reads wherever the game window is on screen, focused or not; it only has to be visible.
    fn read(&mut self, cfg: &Config) -> Result<Vec<Row>, String> {
        let mut fg =
            locate(&cfg.process_name).ok_or_else(|| format!("game not running: {}", crate::capture::diagnose(&cfg.process_name)))?;
        self.source = Some(fg.source);
        self.measured = Some((fg.w, fg.h));
        if self.settings_read.is_none_or(|t| t.elapsed() >= SETTINGS_PERIOD) {
            self.settings_read = Some(Instant::now());
            self.settings.poll();
        }
        // when the window is hidden from us, the fallbacks can only guess its size: the game's own setting says it.
        // A size set by hand wins over everything, when the game's settings are not followed or don't hold one.
        let saved = self.settings.size.filter(|_| cfg.read_game_settings);
        let by_hand = cfg.game_size().filter(|_| saved.is_none());
        let guessed = matches!(fg.source, Source::LastKnown | Source::MainScreen);
        if let Some((w, h)) = by_hand.or(saved.filter(|_| guessed)) {
            (fg.w, fg.h) = (w, h);
        }
        let scale = self.icon_scale(cfg);
        let curve = self.hud_curve(cfg);
        let flat = menu_box(fg.w, fg.h, scale);
        let col = self.grab_column(&fg, flat, scale, curve, false)?;
        let mut rows = self.matcher.read_rows(&col, fg.h, (flat.0, flat.1), scale);
        // the window's picture can be stale or wrong (seen on some setups): what the screen shows settles it
        if rows.is_empty()
            && self.grabber.captured == Captured::Window
            && self.screen_tried.is_none_or(|t| t.elapsed() >= SCREEN_CHECK_PERIOD)
        {
            self.screen_tried = Some(Instant::now());
            let col = self.grab_column(&fg, flat, scale, curve, true)?;
            let on_screen = self.matcher.read_rows(&col, fg.h, (flat.0, flat.1), scale);
            if !on_screen.is_empty() {
                self.grabber.distrust_window();
                self.grabber.captured = Captured::ScreenOverWindow;
                rows = on_screen;
            }
        }
        self.read_from = Some(match self.grabber.captured {
            Captured::Screen => "the screen",
            Captured::Window => "its window (the screen doesn't show it)",
            Captured::ScreenFallback => "the screen (it doesn't show the game, and its window gave no picture)",
            Captured::ScreenOverWindow => "the screen (its window's picture read nothing where the screen did)",
        });
        self.last_rows = Some((rows.len(), scale));
        // nothing at this scale: the game's HUD scale may differ, unless it is known (set by hand, or from the game's
        // settings) or the HUD is curved, where the search below can't place the flat HUD
        if rows.is_empty()
            && cfg.read_game_settings
            && self.settings.hud.is_none()
            && self.hud_curve(cfg) == 0.0
            && self.scale_tried.is_none_or(|t| t.elapsed() >= SCALE_PERIOD)
        {
            self.scale_tried = Some(Instant::now());
            let (x0, y0, x1, y1) = hud_scale_box(fg.w, fg.h);
            let img = self.grabber.grab_game(&fg, x0, y0, x1 - x0, y1 - y0)?;
            let found = self.matcher.find_hud_scale(&img, fg.h, (x0, y0)).map(|(s, _)| s);
            self.note_hud_scale(found);
        }
        Ok(rows)
    }

    /// The menu column, flattened when the HUD is curved; from the screen only when `screen`.
    fn grab_column(
        &mut self,
        fg: &GameWindow,
        flat: (usize, usize, usize, usize),
        scale: f64,
        curve: f64,
        screen: bool,
    ) -> Result<Img, String> {
        let warp = Warp::new(scale, curve, fg.h);
        let (x0, y0, x1, y1) = warp.as_ref().map_or(flat, |w| w.source_box(flat, fg.w));
        let img = if screen {
            self.grabber.grab_game_screen(fg, x0, y0, x1 - x0, y1 - y0)?
        } else {
            let img = self.grabber.grab_game(fg, x0, y0, x1 - x0, y1 - y0)?;
            self.hidden_by = self.grabber.hidden_by.clone();
            img
        };
        let Some(warp) = warp else {
            self.flattener = None;
            return Ok(img);
        };
        if self.flattener.as_ref().is_none_or(|f| f.warp != warp || f.flat != flat || f.origin != (x0, y0)) {
            self.flattener = Some(Flattener::new(warp, flat, (x0, y0)));
        }
        Ok(self.flattener.as_ref().expect("just set").apply(&img))
    }

    /// The HUD scale the rows are read at: the game's own setting, else the one found on screen, else the one set by
    /// hand; and that one alone when the game's settings are not to be followed.
    pub fn icon_scale(&self, cfg: &Config) -> f64 {
        if !cfg.read_game_settings {
            cfg.icon_scale
        } else if let Some(hud) = self.settings.hud {
            hud.scale / GAME_SCALE_AT_ONE
        } else {
            self.hud_scale.unwrap_or(cfg.icon_scale)
        }
    }

    /// The HUD curve the column is flattened for: the game's own setting; the one set by hand when the game's
    /// settings are not to be followed or can't be found, as a curve can't be found on screen.
    pub fn hud_curve(&self, cfg: &Config) -> f64 {
        let game = self.settings.hud.filter(|_| cfg.read_game_settings).map(|h| h.curve);
        game.or(cfg.curve_set()).unwrap_or(0.0)
    }

    /// For the Scan key's panel: whether the game's HUD settings were found, the game's HUD Scale and HUD Curve the
    /// rows are read at, and the resolution the game saved. Reads the files, which are there whether the game runs
    /// or not.
    pub fn hud_in_use(&mut self, cfg: &Config) -> (bool, f64, f64, Option<(usize, usize)>) {
        self.settings.poll();
        let (file, scale, curve) = self.hud_values(cfg);
        (file, scale, curve, self.settings.size)
    }

    fn hud_values(&self, cfg: &Config) -> (bool, f64, f64) {
        (self.settings.hud.is_some(), self.icon_scale(cfg) * GAME_SCALE_AT_ONE, self.hud_curve(cfg))
    }

    /// Looks at the game's settings files again; they are there whether the game runs or not.
    pub fn poll_game_settings(&mut self) {
        self.settings.poll();
    }

    /// The key bindings read from the game's settings, if found.
    pub fn game_keys(&self) -> Option<GameKeys> {
        self.settings.keys.clone()
    }

    /// The HUD settings read from the game's settings file, if found.
    pub fn game_hud(&self) -> Option<GameHud> {
        self.settings.hud
    }

    /// A HUD scale search's result. It is taken once read the same twice in a row, so one frame of scenery that
    /// happens to look like Reinforce changes nothing; none found keeps the scale known. Returns whether it changed.
    fn note_hud_scale(&mut self, found: Option<f64>) -> bool {
        let again = found.zip(self.scale_seen).is_some_and(|(a, b)| (a - b).abs() <= SCALE_AGREE);
        self.scale_seen = found;
        let Some(s) = found.filter(|_| again) else { return false };
        if self.hud_scale.is_some_and(|h| (h - s).abs() <= SCALE_AGREE) || (self.hud_scale.is_none() && (s - 1.0).abs() <= SCALE_AGREE) {
            return false;
        }
        self.hud_scale = Some(s);
        true
    }

    /// Fill a slot. A different stratagem replaces the current one with a better reading, or when it
    /// keeps reading surely for TAKEOVER_SCANS in a row: objective stratagems change in place during a
    /// mission (SSSD Delivery becomes Upload Data). An unsure reading never replaces a sure one.
    ///
    /// A stratagem known in another slot replaces nothing: the menu moved along, and the slots with it (see
    /// move_along). So it did when one the game gives shows where one of the player's sat (see make_room). Either
    /// takes a sure reading that lasts, or a `settled` one (see menu_read): a better score is not enough to move
    /// slots read surely. Returns whether the loadout changed.
    fn set_slot(&mut self, r: &Row, settled: bool) -> bool {
        if let Some(cur) = self.slots.get_mut(&r.slot).filter(|cur| cur.index == r.index) {
            cur.score = cur.score.max(r.score);
            cur.sure |= r.sure;
            cur.challenger = None;
            cur.prefilled = false;
            return false;
        }
        let held = self.slots.iter().find(|(_, s)| s.index == r.index).map(|(&k, _)| k);
        let comes_in = held.is_none() && self.given(r.index) && self.slots.get(&r.slot).is_some_and(|cur| !self.given(cur.index));
        if let Some(cur) = self.slots.get_mut(&r.slot) {
            let streak = match cur.challenger {
                Some((i, n)) if i == r.index => n + 1,
                _ => 1,
            };
            cur.challenger = Some((r.index, streak));
            let lasts = r.sure && (settled || streak >= TAKEOVER_SCANS);
            let better = (cur.sure, cur.score) < (r.sure, r.score);
            let moves = held.is_some() || comes_in;
            if !lasts && !(better && !(moves && cur.sure)) {
                return false;
            }
        }
        match held {
            Some(from) => {
                self.move_along(from, r.slot);
                if let Some(s) = self.slots.get_mut(&r.slot) {
                    s.score = s.score.max(r.score);
                    s.sure |= r.sure;
                    s.prefilled = false;
                }
            }
            None => {
                if comes_in {
                    self.make_room(r.slot);
                }
                let cooldown_s = self.cooldown_s(r.index);
                self.slots.insert(r.slot, Slot::new(r, cooldown_s));
            }
        }
        true
    }

    /// Whether the game gives this stratagem (Reinforce, a mission's Hellbomb, an event's) rather than the player
    /// bringing it. The game lists its own first, and only those come into the menu or leave it during a mission.
    fn given(&self, index: usize) -> bool {
        self.matcher.catalog[index].given()
    }

    /// The first slot of the run of the player's stratagems that ends just above `slot`: a stratagem coming into
    /// the menu pushes that whole run down, as the game lists its own before the player's.
    fn run_start(&self, slot: usize) -> usize {
        let mut first = slot;
        while first > 0 && self.slots.get(&(first - 1)).is_some_and(|s| !self.given(s.index)) {
            first -= 1;
        }
        first
    }

    /// Move every slot from `first` on `by` slots down, each with what it has been showing.
    fn push_down(&mut self, first: usize, by: usize) {
        for (k, mut s) in self.slots.split_off(&first) {
            s.challenger = None;
            self.slots.insert(k + by, s);
        }
        self.pending.clear();
        self.matcher.reset(); // its per-slot memory of where each icon sat no longer holds
    }

    /// The stratagem of slot `from` shows at slot `to`: the menu moved along, and every slot keeps what it has been
    /// showing (its cooldown, timer and badge). Further down, a stratagem came in above it: the player's stratagems
    /// listed just before it moved with it, and so did everything after; the slots left behind are not known yet.
    /// Further up, as many rows left the menu above it (see gone_above).
    fn move_along(&mut self, from: usize, to: usize) {
        if to > from {
            let first = self.run_start(from);
            self.push_down(first, to - from);
            return;
        }
        let gone = self.gone_above(from, from - to);
        for (k, mut s) in std::mem::take(&mut self.slots) {
            if !gone.contains(&k) {
                s.challenger = None;
                self.slots.insert(k - gone.iter().filter(|&&g| g < k).count(), s);
            }
        }
        self.pending.clear();
        self.matcher.reset();
    }

    /// Which `n` slots above `from` left the menu when the rows from there on moved up: slots nothing is known of and
    /// the stratagems a mission gives first, then a used SOS Beacon, then the player's own; the nearest first.
    /// Reinforce and Resupply stay for the whole mission.
    fn gone_above(&self, from: usize, n: usize) -> Vec<usize> {
        let rank = |k: usize| match self.slots.get(&k) {
            None => 0,
            Some(s) => match self.matcher.catalog[s.index].name.as_str() {
                "Reinforce" | "Resupply" => 3,
                "SoS Beacon" => 1,
                _ if self.given(s.index) => 0,
                _ => 2,
            },
        };
        let mut above: Vec<usize> = (0..from).collect();
        above.sort_by_key(|&k| (rank(k), from - k));
        above.truncate(n);
        above
    }

    /// One of the game's stratagems shows at slot `at`, where one of the player's sat: it came into the menu above
    /// the player's, which all moved down to leave it the slot.
    fn make_room(&mut self, at: usize) {
        let first = self.run_start(at);
        self.push_down(first, at - first + 1);
    }

    /// Through the game's overlay one icon can pass for another (a Precision Strike called in read as SEAF Artillery): an
    /// overlaid row naming a stratagem no slot holds is read as its slot's own. So is one naming a stratagem another
    /// slot holds, when the slot's own is on its way and that one is not: of the two, the one called in is the one
    /// under the overlay. Not a row showing its arrows, which is in the clear even when it reads as covered (dimmed, it
    /// does). And not when the slot's own stratagem is read elsewhere in the same scan: the menu moved along, and the
    /// row is the newcomer it says it is.
    fn keep_overlaid(&self, rows: &[Row]) -> Vec<Row> {
        rows.iter()
            .map(|r| {
                let covered = r.fill_top > OVERLAID_FILL || r.fill_bottom > OVERLAID_FILL;
                let overlaid = matches!(r.status, Status::Active | Status::Cooldown | Status::Unavailable)
                    || (r.status == Status::Unknown && r.code.is_none() && covered);
                let named = self.slots.values().find(|s| s.index == r.index);
                match self.slots.get(&r.slot) {
                    Some(cur)
                        if overlaid
                            && cur.index != r.index
                            && !cur.prefilled
                            && named.is_none_or(|n| cur.status == Status::Active && n.status != Status::Active)
                            && rows.iter().all(|o| o.index != cur.index) =>
                    {
                        Row { index: cur.index, sure: cur.sure, code: None, ..r.clone() }
                    }
                    _ => r.clone(),
                }
            })
            .collect()
    }

    /// The rows of one reading that may fill slots: not those naming a stratagem the reading shows twice, as the menu
    /// lists each once and one of the two is a misread.
    fn once(rows: &[Row]) -> impl Iterator<Item = &Row> {
        rows.iter().filter(|r| rows.iter().filter(|o| o.index == r.index).count() == 1)
    }

    /// Whether the stratagem menu is open on screen now, as the player may have left it open. Read twice, as a
    /// menu closing after a code was entered still shows for a moment.
    pub fn menu_showing(&mut self, cfg: &Config) -> bool {
        let mut open = || self.read(cfg).is_ok_and(|rows| self.open_menu(&rows).is_some());
        open() && {
            sleep(MENU_STILL_OPEN);
            open()
        }
    }

    /// The rows' layout as (slot, stratagem) when they are the open menu: every slot from the first on, at least
    /// MENU_OPEN_ROWS of them, each read surely and no stratagem twice, starting with Reinforce, which every mission
    /// lists first.
    fn open_menu(&self, rows: &[Row]) -> Option<Vec<(usize, usize)>> {
        let whole = rows.len() >= MENU_OPEN_ROWS && rows.iter().enumerate().all(|(k, r)| r.slot == k && r.sure);
        let reinforce = rows.first().is_some_and(|r| self.matcher.catalog[r.index].name == "Reinforce");
        let once = rows.iter().enumerate().all(|(k, r)| rows[..k].iter().all(|o| o.index != r.index));
        (whole && reinforce && once).then(|| rows.iter().map(|r| (r.slot, r.index)).collect())
    }

    /// Lay the slots out as the open menu shows them (`rows`, see open_menu): each stratagem goes to its slot with
    /// what it has been showing (its cooldown, timer and badge), one the menu has just added comes in, and one it no
    /// longer lists goes. The game moves the menu along when a mission hands out a stratagem (SEAF Artillery comes in
    /// after Resupply) or takes one back (a used SOS Beacon), which slot-by-slot readings would follow only stratagem
    /// by stratagem, mixing old and new places meanwhile. Returns whether the layout changed.
    fn relayout(&mut self, rows: &[Row]) -> bool {
        let now: Vec<(usize, usize)> = self.slots.iter().map(|(&k, s)| (k, s.index)).collect();
        let shown: Vec<(usize, usize)> = rows.iter().map(|r| (r.slot, r.index)).collect();
        if now == shown {
            return false;
        }
        // a reading that stops where busy slots begin missed their covered icons: they are still in the menu
        let busy = |s: &Slot| matches!(s.status, Status::Cooldown | Status::Active | Status::Unavailable);
        if now.starts_with(&shown) && self.slots.range(shown.len()..).all(|(_, s)| busy(s)) {
            return false;
        }
        let mut by_stratagem: HashMap<usize, Slot> = std::mem::take(&mut self.slots).into_values().map(|s| (s.index, s)).collect();
        for r in rows {
            let mut slot = match by_stratagem.remove(&r.index) {
                Some(s) => s,
                None => Slot::new(r, self.cooldown_s(r.index)),
            };
            (slot.prefilled, slot.challenger, slot.sure) = (false, None, true);
            slot.score = slot.score.max(r.score);
            self.slots.insert(r.slot, slot);
        }
        self.pending.clear();
        self.matcher.reset(); // its per-slot memory of where each icon sat no longer holds
        true
    }

    /// Update status and progress of slots whose row was just seen holding the stratagem we already know.
    fn note_statuses(&mut self, rows: &[Row], need: u32) -> bool {
        let mut changed = false;
        for r in rows {
            if let Some(s) = self.slots.get_mut(&r.slot).filter(|s| s.index == r.index) {
                s.seen_at = Instant::now();
                let before = s.status;
                changed |= s.note(r.status, need);
                if r.status == s.status {
                    s.observe_fill(r);
                }
                if s.status != Status::Active {
                    s.lands = None;
                } else if r.status == Status::Active && r.landed {
                    // the Inbound timer says when the pod lands; without one (Impact, or a timer that didn't read),
                    // it is landing now, unless a timer read earlier said later
                    let now = Instant::now();
                    s.lands = match r.timer {
                        Some(secs) => Some(now + Duration::from_secs(secs as u64)),
                        None => Some(s.lands.unwrap_or(now)),
                    };
                }
                // learn the real cooldown from one seen whole: ship upgrades make it shorter than the wiki's
                match (before, s.status) {
                    // a call-in seen on its way, then cooling, has just started its cooldown; otherwise only a
                    // full fill says so (and a fill can read low, see observe_timer)
                    (b, Status::Cooldown) if b != Status::Cooldown => {
                        s.cooldown_from = (b == Status::Active || r.fill_bottom >= 0.9).then(Instant::now);
                    }
                    (Status::Cooldown, Status::Ready) => {
                        if let Some(t) = s.cooldown_from.take() {
                            let secs = t.elapsed().as_secs_f32();
                            if secs > 5.0 {
                                self.learned.insert(s.index, secs);
                                s.cooldown_s = secs;
                                s.rate = None;
                            }
                        }
                    }
                    _ => {}
                }
                if let Some(secs) = r.timer.filter(|_| (r.status, s.status) == (Status::Cooldown, Status::Cooldown))
                    && let Some(length) = s.observe_timer(secs, Instant::now())
                {
                    self.learned.insert(s.index, length);
                }
                if r.badge.is_some() && r.badge != s.badge {
                    s.badge = r.badge.clone();
                    changed = true;
                }
                if let Some(read) = r.code.as_ref().filter(|_| r.sure) {
                    let codes: Vec<&str> = self.matcher.catalog[s.index].codes().collect();
                    // no code starts another in the game: a read that goes with another stratagem's code and not
                    // with this one's was read off the wrong row, and this key never types it
                    let fits = |c: &str| c.starts_with(read.as_str()) || read.starts_with(c);
                    let others = self.matcher.catalog.iter().enumerate().filter(|(i, _)| *i != s.index);
                    let foreign = !codes.iter().any(|c| fits(c)) && others.flat_map(|(_, o)| o.codes()).any(fits);
                    if !foreign {
                        changed |= s.note_code(read, &codes);
                    }
                }
            }
        }
        changed
    }

    /// One auto-scan step. Every reading must repeat on consecutive scans before it counts:
    /// rows sliding in or out pass through neighbouring slot positions for a frame or two.
    pub fn scan(&mut self, cfg: &Config) -> bool {
        let t = Instant::now();
        let rows = match self.read(cfg) {
            Ok(rows) => rows,
            Err(e) => {
                self.focused = false;
                self.last_error = Some(e);
                return false;
            }
        };
        self.update(&rows, cfg, t)
    }

    /// The scan step once the rows are read (`t`: when the scan started); apart so tests can feed rows.
    fn update(&mut self, rows: &[Row], cfg: &Config, t: Instant) -> bool {
        let rows = &self.keep_overlaid(rows);
        self.focused = true;
        self.last_error = None;
        if !rows.is_empty() {
            self.last_hud = Some(Instant::now());
        } else if self.last_hud.is_some_and(|t| t.elapsed() > LOBBY_RESET) {
            // the mission is over, or only the map or a death hid the HUD: clear the slots, once, so that a loadout read
            // on the loadout screen afterwards stays. What the player chose stays too: only the next card replaces it
            self.last_hud = None;
            if !self.slots.is_empty() {
                self.clear();
                return true;
            }
        } else if !self.slots.is_empty() && self.mission_slots() == 0 && self.card_seen.is_some_and(|t| t.elapsed() > CARD_KEPT) {
            self.forget();
            return true;
        }
        self.scan_ms = t.elapsed().as_secs_f64() * 1000.0;
        // the open menu, read the same on confirm_scans scans in a row, lays the slots out as it shows them
        let mut changed = false;
        // the mission HUD is up: the loadout screen's stratagems are no longer unavailable, only not read yet
        if !rows.is_empty() {
            for s in self.slots.values_mut().filter(|s| s.prefilled && s.status == Status::Unavailable) {
                s.status = Status::Unknown;
                changed = true;
            }
        }
        match self.open_menu(rows) {
            Some(layout) => {
                let n = match &self.layout {
                    Some((seen, n)) if *seen == layout => n + 1,
                    _ => 1,
                };
                self.layout = Some((layout, n));
                if n >= cfg.confirm_scans {
                    changed |= self.relayout(rows);
                }
            }
            None => self.layout = None,
        }
        let seen: HashMap<(usize, usize), &Row> = Self::once(rows).map(|r| ((r.slot, r.index), r)).collect();
        self.pending.retain(|k, _| seen.contains_key(k));
        for (key, r) in &seen {
            let n = self.pending.entry(*key).or_default();
            *n += 1;
            let need = cfg.confirm_scans * if r.sure { 1 } else { UNSURE_FACTOR };
            if *n >= need {
                changed |= self.set_slot(r, false);
            }
        }
        changed |= self.note_statuses(rows, cfg.confirm_scans);
        if !rows.is_empty() {
            for s in self.slots.values_mut() {
                let gone = s.seen_at.elapsed();
                let landed = match s.lands {
                    Some(at) => gone > ACTIVE_GONE && Instant::now() >= at,
                    None => gone > ACTIVATING_GONE, // seen only "Activating": most likely thrown and in the air
                };
                if s.status == Status::Active && s.assumed.is_none() && landed {
                    // cooling from when the pod landed, as the Inbound timer said, or from when the row went
                    let from = s.lands.map_or(s.seen_at, |at| at.max(s.seen_at));
                    (s.status, s.next, s.fill, s.fill_at, s.rate, s.ends) = (Status::Cooldown, None, 1.0, from, None, None);
                    (s.cooldown_from, s.lands) = (Some(from), None);
                    changed = true;
                }
            }
        }
        changed
    }

    /// Open the menu if it is closed, read it, and close it again. The menu stays open only until it has settled on
    /// screen (see read_open_menu), and the plugin presses the menu key again only to close a menu it opened. A menu
    /// the player has open, or is opening, is left alone: a press would close it under them, mid-code.
    pub fn scan_menu(&mut self, cfg: &Config) -> Result<bool, String> {
        if Engine::game_focused(cfg).is_none() {
            return Err("game not in focus; the menu key would go to another window".into());
        }
        let _busy = FIRING.try_lock().map_err(|_| "busy entering a stratagem")?;
        let wait = Duration::from_millis(cfg.menu_open_delay_ms + cfg.scan_open_wait_ms);
        let before = self.read(cfg)?;
        self.menu_open_ms = None;
        if before.len() >= MENU_OPEN_ROWS {
            self.menu_rows = vec![before.len()];
            return Ok(self.menu_read(&[before]));
        }
        if input::held(&cfg.menu_key) {
            return Err("the player is holding the menu key".into());
        }
        let reads = if cfg.menu_mode == "hold" {
            input::down(&cfg.menu_key)?;
            let pressed = Instant::now();
            let after = self.read_open_menu(cfg, wait);
            input::up(&cfg.menu_key)?;
            self.menu_open_ms = Some(pressed.elapsed().as_millis() as u64);
            let (after, agreed) = after?;
            [Some(before), agreed, Some(after)].into_iter().flatten().collect()
        } else {
            let hold = cfg.key_hold_ms.max(MENU_TAP_MS);
            input::tap(&cfg.menu_key, hold)?;
            let pressed = Instant::now();
            let (mut after, agreed) = self.read_open_menu(cfg, wait)?;
            if after.len() < MENU_OPEN_ROWS {
                // not open (yet): the game may still be ignoring the key, or be slow to show the menu
                sleep(MENU_LATE);
                after = self.read(cfg)?;
            }
            if after.len() >= MENU_OPEN_ROWS {
                // opened by the tap: close it, and check, as the game has been seen to ignore a closing tap
                input::tap(&cfg.menu_key, hold)?;
                self.menu_open_ms = Some(pressed.elapsed().as_millis() as u64);
                for _ in 0..2 {
                    if self.menu_closes(cfg)? {
                        break;
                    }
                    input::tap(&cfg.menu_key, hold)?;
                }
                [Some(before), agreed, Some(after)].into_iter().flatten().collect()
            } else {
                // the game ignored the tap: nothing to put back
                vec![before, after]
            }
        };
        self.menu_rows = reads.iter().map(Vec::len).collect();
        Ok(self.menu_read(&reads))
    }

    /// Right after the menu key: read the screen every MENU_POLL until the menu has settled (menu_settled), or for
    /// `max` at most; the last reading, and the one before it when the two agree (another reading of the codes).
    fn read_open_menu(&mut self, cfg: &Config, max: Duration) -> Result<(Vec<Row>, Option<Vec<Row>>), String> {
        let start = Instant::now();
        let mut last: Option<Vec<Row>> = None;
        loop {
            sleep(MENU_POLL);
            let rows = self.read(cfg)?;
            if menu_settled(last.as_deref(), &rows) {
                return Ok((rows, last));
            }
            if start.elapsed() >= max {
                return Ok((rows, None));
            }
            last = Some(rows);
        }
    }

    /// Whether the menu closes within MENU_CLOSE_CHECK after the closing tap.
    fn menu_closes(&mut self, cfg: &Config) -> Result<bool, String> {
        let start = Instant::now();
        while start.elapsed() < MENU_CLOSE_CHECK {
            sleep(MENU_POLL);
            if self.read(cfg)?.len() < MENU_OPEN_ROWS {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Take in the readings around opening the menu: every sure row fills its slot at once and statuses count from
    /// one reading. A row read the same in two of them had settled on screen, and takes its slot whatever was there.
    /// The open menu lists every slot, so a slot still only known from the loadout screen is not part of this mission
    /// and goes. Returns whether the loadout changed.
    fn menu_read(&mut self, reads: &[Vec<Row>]) -> bool {
        let reads: Vec<Vec<Row>> = reads.iter().map(|rows| self.keep_overlaid(rows)).collect();
        let reads = &reads[..];
        let mut changed = false;
        if let Some(open) = reads.iter().rev().find(|rows| self.open_menu(rows).is_some()) {
            changed |= self.relayout(open);
        }
        for (n, rows) in reads.iter().enumerate() {
            for r in Self::once(rows).filter(|r| r.sure) {
                let same = |o: &Row| (o.slot, o.index) == (r.slot, r.index);
                let settled = reads.iter().enumerate().any(|(m, other)| m != n && other.iter().any(same));
                changed |= self.set_slot(r, settled);
            }
        }
        for rows in reads {
            changed |= self.note_statuses(rows, 1);
        }
        if reads.iter().any(|rows| rows.len() >= MENU_OPEN_ROWS) && self.slots.values().any(|s| s.prefilled) {
            self.slots.retain(|_, s| !s.prefilled);
            changed = true;
        }
        changed
    }
}

/// Whether the open menu has settled: at least MENU_OPEN_ROWS rows, each with its status line read, the same
/// stratagems at the same places with the same statuses as the reading before. The rows slide in when the menu opens,
/// and one reading of them may still catch a row on its way.
fn menu_settled(before: Option<&[Row]>, rows: &[Row]) -> bool {
    let key = |rows: &[Row]| rows.iter().map(|r| (r.slot, r.index, r.status)).collect::<Vec<_>>();
    rows.len() >= MENU_OPEN_ROWS && rows.iter().all(|r| r.status != Status::Unknown) && before.is_some_and(|b| key(b) == key(rows))
}

/// The bound key for each arrow of a code ("UDRL..."); any other character is skipped.
fn code_keys<'a>(code: &'a str, cfg: &'a Config) -> impl Iterator<Item = &'a str> {
    code.chars().filter_map(move |c| match c {
        'U' => Some(cfg.up.as_str()),
        'D' => Some(cfg.down.as_str()),
        'L' => Some(cfg.left.as_str()),
        'R' => Some(cfg.right.as_str()),
        _ => None,
    })
}

/// Enter a stratagem's code ("UDRL..."), then throw it when `throw` is set and a throw key is bound. Does not need
/// the engine, so scanning carries on meanwhile. `open`: the menu is already open (see Engine::menu_showing), so a
/// toggling menu key is tapped twice, to close it and open it afresh.
pub fn fire(code: &str, cfg: &Config, throw: bool, open: bool) -> Result<(), String> {
    if Engine::game_focused(cfg).is_none() {
        let (pid, name) = crate::capture::foreground_owner();
        let game = locate(&cfg.process_name).map_or("not found".to_string(), |g| format!("pid {} via {:?}", g.pid, g.source));
        return Err(format!("game not in focus: foreground is {name} (pid {pid}), game {game}"));
    }
    let _busy = FIRING.try_lock().map_err(|_| "busy entering a stratagem")?;
    let gap = Duration::from_millis(cfg.key_delay_ms);
    if cfg.menu_mode == "hold" {
        input::down(&cfg.menu_key)?;
        sleep(Duration::from_millis(cfg.menu_open_delay_ms));
    } else {
        if open {
            // close it first: one tap alone would close it, and arrows already entered would spoil the code
            input::tap(&cfg.menu_key, cfg.key_hold_ms)?;
            sleep(Duration::from_millis(cfg.menu_open_delay_ms));
        }
        input::tap(&cfg.menu_key, cfg.key_hold_ms)?;
        sleep(Duration::from_millis(cfg.menu_open_delay_ms));
    }
    let mut result = Ok(());
    for key in code_keys(code, cfg) {
        if let Err(e) = input::tap(key, cfg.key_hold_ms) {
            result = Err(e);
            break;
        }
        sleep(gap);
    }
    if cfg.menu_mode == "hold" {
        input::up(&cfg.menu_key)?;
    }
    result?;
    if throw && !cfg.throw_key.is_empty() {
        sleep(gap * 2);
        input::tap(&cfg.throw_key, cfg.key_hold_ms)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! Slot logic driven through `update` with hand-made rows. Waits are simulated by moving the
    //! slot's timestamps into the past, so nothing here sleeps.

    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use serde_json::json;

    use crate::matcher::column_box;

    use super::*;
    use crate::img::Img;

    fn data() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../data")
    }

    fn engine() -> Engine {
        Engine::new(&Data::Dir(data())).expect("engine loads the catalog")
    }

    fn idx(e: &Engine, name: &str) -> usize {
        e.matcher.catalog.iter().position(|s| s.name == name).unwrap_or_else(|| panic!("{name} not in the catalog"))
    }

    fn row(index: usize, slot: usize, status: Status) -> Row {
        Row {
            index,
            score: 0.95,
            sure: true,
            slot,
            status,
            fill_bottom: 0.0,
            fill_top: 0.0,
            badge: None,
            timer: None,
            code: None,
            landed: false,
        }
    }

    fn badge(hash: u64) -> Badge {
        Badge { hash, w: 1, h: 1, bits: Arc::new(vec![true]), number: None }
    }

    /// An instant `secs` seconds ago.
    fn ago(secs: f32) -> Instant {
        Instant::now().checked_sub(Duration::from_secs_f32(secs)).expect("system uptime shorter than the simulated wait")
    }

    fn feed(e: &mut Engine, rows: &[Row]) -> bool {
        e.update(rows, &Config::default(), Instant::now())
    }

    /// Feed the same rows `n` times; whether the last scan changed the loadout.
    fn feed_n(e: &mut Engine, rows: &[Row], n: usize) -> bool {
        (0..n).map(|_| feed(e, rows)).last().unwrap_or(false)
    }

    fn view(e: &Engine, slot: usize) -> SlotView {
        e.loadout().get(slot).cloned().flatten().unwrap_or_else(|| panic!("slot {slot} empty"))
    }

    fn names(e: &Engine) -> Vec<String> {
        e.loadout().iter().map(|v| v.as_ref().map_or("-".to_string(), |v| e.matcher.catalog[v.index].name.clone())).collect()
    }

    fn cfg_debug(v: serde_json::Value) -> String {
        format!("{:?}", Config::from_json(&v))
    }

    // ---- Config::from_json ----

    #[test]
    fn throwing_after_the_code_is_a_setting_of_its_own() {
        assert!(!Config::default().auto_throw);
        let c = |v: serde_json::Value| Config::from_json(&v);
        assert!(!c(json!({ "throw_key": "mouse1", "auto_throw": false })).auto_throw);
        assert!(c(json!({ "throw_key": "mouse1", "auto_throw": true })).auto_throw);
        // a configuration from before the setting: a throw key set meant throwing
        assert!(c(json!({ "throw_key": "mouse1" })).auto_throw);
        assert!(!c(json!({ "throw_key": "" })).auto_throw && !c(json!({})).auto_throw);
    }

    #[test]
    fn config_defaults() {
        let d = Config::default();
        assert!(d.auto_scan && d.auto_menu_scan);
        assert_eq!((d.scan_period, d.confirm_scans, d.icon_scale), (0.15, 2, 1.0));
        assert_eq!(d.process_name, "helldivers2.exe");
        assert_eq!((d.menu_key.as_str(), d.menu_mode.as_str()), ("lctrl", "hold"));
        assert_eq!([d.up.as_str(), d.down.as_str(), d.left.as_str(), d.right.as_str()], ["w", "s", "a", "d"]);
        assert_eq!(d.throw_key, "");
        assert_eq!((d.menu_open_delay_ms, d.scan_open_wait_ms, d.key_hold_ms, d.key_delay_ms), (120, 350, 35, 40));
        for key in [&d.menu_key, &d.up, &d.down, &d.left, &d.right] {
            assert!(input::valid(key), "default key {key} is not a valid key name");
        }
    }

    #[test]
    fn config_empty_or_not_an_object_is_default() {
        let d = format!("{:?}", Config::default());
        for v in [json!({}), json!(null), json!([1, 2]), json!("lctrl"), json!(3)] {
            assert_eq!(cfg_debug(v.clone()), d, "{v}");
        }
    }

    #[test]
    fn config_reads_every_field() {
        let c = Config::from_json(&json!({
            "auto_scan": false,
            "auto_menu_scan": false,
            "scan_period": 0.5,
            "confirm_scans": 3,
            "icon_scale": 1.25,
            "resolution": "1920x1080",
            "process_name": "HellDivers2.EXE",
            "menu_key": "mouse4",
            "menu_mode": "toggle",
            "up": "up",
            "down": "down",
            "left": "left",
            "right": "right",
            "throw_key": "mouse1",
            "menu_open_delay_ms": 200,
            "scan_open_wait_ms": 500,
            "key_hold_ms": 50,
            "key_delay_ms": 60
        }));
        assert!(!c.auto_scan && !c.auto_menu_scan);
        assert_eq!((c.scan_period, c.confirm_scans, c.icon_scale), (0.5, 3, 1.25));
        assert_eq!(c.game_size(), Some((1920, 1080)));
        assert_eq!(c.process_name, "helldivers2.exe", "process name is lowercased");
        assert_eq!((c.menu_key.as_str(), c.menu_mode.as_str(), c.throw_key.as_str()), ("mouse4", "toggle", "mouse1"));
        assert_eq!([c.up.as_str(), c.down.as_str(), c.left.as_str(), c.right.as_str()], ["up", "down", "left", "right"]);
        assert_eq!((c.menu_open_delay_ms, c.scan_open_wait_ms, c.key_hold_ms, c.key_delay_ms), (200, 500, 50, 60));
    }

    #[test]
    fn config_missing_fields_keep_their_default() {
        let c = Config::from_json(&json!({ "menu_key": "f1", "unknown_field": 7 }));
        let d = Config::default();
        assert_eq!(c.menu_key, "f1");
        assert_eq!(format!("{:?}", Config { menu_key: d.menu_key.clone(), ..c }), format!("{d:?}"));
    }

    #[test]
    fn config_clamps_numbers() {
        let c = |v| Config::from_json(&v);
        assert_eq!(c(json!({ "scan_period": 0.01 })).scan_period, 0.1);
        assert_eq!(c(json!({ "scan_period": -3.0 })).scan_period, 0.1);
        assert_eq!(c(json!({ "scan_period": 600.0 })).scan_period, 60.0);
        assert_eq!(c(json!({ "confirm_scans": 0 })).confirm_scans, 1);
        assert_eq!(c(json!({ "confirm_scans": 50 })).confirm_scans, 10);
        assert_eq!(c(json!({ "icon_scale": 0.1 })).icon_scale, 0.5);
        assert_eq!(c(json!({ "icon_scale": 9.0 })).icon_scale, 2.0);
    }

    #[test]
    fn config_bad_key_names_fall_back_one_by_one() {
        let c = Config::from_json(&json!({
            "menu_key": "hyper",
            "up": "W",
            "down": "",
            "left": "mouse9",
            "right": "ctrl+d",
            "throw_key": "nope",
            "key_hold_ms": 77
        }));
        assert_eq!([c.menu_key.as_str(), c.up.as_str(), c.down.as_str(), c.left.as_str(), c.right.as_str()], ["lctrl", "w", "s", "a", "d"]);
        assert_eq!(c.throw_key, "", "an invalid throw key is dropped");
        assert_eq!(c.key_hold_ms, 77, "valid fields next to invalid key names are kept");
    }

    #[test]
    fn config_resolution_is_auto_or_a_sane_size() {
        let c = |v: &str| Config::from_json(&json!({ "resolution": v }));
        assert_eq!(Config::default().resolution, "auto");
        assert_eq!(Config::default().game_size(), None);
        for (given, want, size) in [
            ("2560x1440", "2560x1440", Some((2560, 1440))),
            (" 1920 X 1080 ", "1920x1080", Some((1920, 1080))),
            ("3840x2160", "3840x2160", Some((3840, 2160))),
            ("auto", "auto", None),
            ("", "auto", None),
            ("1080p", "auto", None),
            ("100x100", "auto", None),
            ("99999x1440", "auto", None),
            ("2560x", "auto", None),
            ("x1440", "auto", None),
            ("-2560x1440", "auto", None),
        ] {
            let cfg = c(given);
            assert_eq!((cfg.resolution.as_str(), cfg.game_size()), (want, size), "{given:?}");
        }
    }

    #[test]
    fn config_hud_curve_is_auto_or_zero_to_one() {
        let c = |v: &str| Config::from_json(&json!({ "hud_curve": v }));
        assert_eq!((Config::default().hud_curve.as_str(), Config::default().curve_set()), ("auto", None));
        for (given, want, set) in [
            ("0.7", "0.7", Some(0.7)),
            ("0", "0", Some(0.0)),
            ("1", "1", Some(1.0)),
            (" AUTO ", "auto", None),
            ("1.5", "auto", None),
            ("x", "auto", None),
        ] {
            let cfg = c(given);
            assert_eq!((cfg.hud_curve.as_str(), cfg.curve_set()), (want, set), "{given:?}");
        }
    }

    #[test]
    fn config_menu_mode_is_hold_unless_toggle() {
        for (given, want) in [("toggle", "toggle"), ("hold", "hold"), ("press", "hold"), ("Toggle", "hold"), ("", "hold")] {
            assert_eq!(Config::from_json(&json!({ "menu_mode": given })).menu_mode, want, "{given}");
        }
    }

    /// A field of the wrong JSON type fails the whole parse, so every field, valid ones included,
    /// falls back to its default (current behaviour of `unwrap_or_default` on the whole struct).
    #[test]
    fn config_a_wrongly_typed_field_resets_every_field() {
        let d = format!("{:?}", Config::default());
        assert_eq!(cfg_debug(json!({ "confirm_scans": "3", "menu_key": "f1" })), d);
        assert_eq!(cfg_debug(json!({ "key_hold_ms": -5, "menu_key": "f1" })), d);
        assert_eq!(cfg_debug(json!({ "auto_scan": "yes", "menu_key": "f1" })), d);
        assert_eq!(cfg_debug(json!({ "scan_period": null, "menu_key": "f1" })), d);
    }

    // ---- code_keys ----

    #[test]
    fn code_keys_follow_the_bindings() {
        let mut cfg = Config::default();
        assert_eq!(code_keys("UDLR", &cfg).collect::<Vec<_>>(), ["w", "s", "a", "d"]);
        assert_eq!(code_keys("RRU", &cfg).collect::<Vec<_>>(), ["d", "d", "w"]);
        assert_eq!(code_keys("", &cfg).count(), 0);
        assert_eq!(code_keys("U x-D\n", &cfg).collect::<Vec<_>>(), ["w", "s"], "other characters are skipped");
        assert_eq!(code_keys("udlr", &cfg).count(), 0, "lowercase letters are not arrows");
        (cfg.up, cfg.down, cfg.left, cfg.right) = ("up".into(), "down".into(), "left".into(), "right".into());
        assert_eq!(code_keys("LDRDRDU", &cfg).collect::<Vec<_>>(), ["left", "down", "right", "down", "right", "down", "up"]);
    }

    #[test]
    fn every_catalog_code_maps_to_one_key_per_arrow() {
        let e = engine();
        let cfg = Config::default();
        for s in &e.matcher.catalog {
            let keys: Vec<&str> = code_keys(&s.code, &cfg).collect();
            assert_eq!(keys.len(), s.code.len(), "{}: {}", s.name, s.code);
            assert!(keys.iter().all(|k| input::valid(k)));
        }
    }

    // ---- cooldown lengths ----

    #[test]
    fn cooldown_from_the_catalog_with_fallback() {
        let mut e = engine();
        for (name, secs) in
            [("Orbital Laser", 300.0), ("Eagle Airstrike", 15.0), ("Resupply", 180.0), ("Reinforce", 0.0), ("Upload Data", 180.0)]
        {
            assert_eq!(e.cooldown_s(idx(&e, name)), secs, "{name}");
        }
        for i in 0..e.matcher.catalog.len() {
            let s = e.cooldown_s(i);
            assert!(s.is_finite() && s >= 0.0, "{}: {s}", e.matcher.catalog[i].name);
        }
        let laser = idx(&e, "Orbital Laser");
        e.learned.insert(laser, 42.0);
        assert_eq!(e.cooldown_s(laser), 42.0, "a measured cooldown wins over the wiki figure");
    }

    // ---- confirmation across scans ----

    #[test]
    fn a_sure_row_needs_confirm_scans_in_a_row() {
        let mut e = engine();
        let r = [row(idx(&e, "Reinforce"), 0, Status::Ready)];
        assert!(!feed(&mut e, &r));
        assert!(e.loadout().is_empty(), "one scan is not enough with confirm_scans = 2");
        assert!(feed(&mut e, &r));
        assert_eq!(names(&e), ["Reinforce"]);
        assert!(!feed(&mut e, &r), "seeing the same loadout again changes nothing");
    }

    #[test]
    fn confirm_scans_of_one_takes_the_first_reading() {
        let mut e = engine();
        let cfg = Config { confirm_scans: 1, ..Config::default() };
        assert!(e.update(&[row(idx(&e, "Reinforce"), 0, Status::Ready)], &cfg, Instant::now()));
        assert_eq!(names(&e), ["Reinforce"]);
    }

    #[test]
    fn an_unsure_row_needs_three_times_as_many_scans() {
        let mut e = engine();
        let r = [Row { sure: false, ..row(idx(&e, "Reinforce"), 0, Status::Ready) }];
        feed_n(&mut e, &r, 5);
        assert!(e.loadout().is_empty());
        assert!(feed(&mut e, &r));
        assert_eq!(names(&e), ["Reinforce"]);
    }

    #[test]
    fn a_missed_scan_restarts_the_count() {
        let mut e = engine();
        let r = [row(idx(&e, "Reinforce"), 0, Status::Ready)];
        feed(&mut e, &r);
        feed(&mut e, &[]);
        feed(&mut e, &r);
        assert!(e.loadout().is_empty(), "the row was not seen on consecutive scans");
        feed(&mut e, &r);
        assert_eq!(names(&e), ["Reinforce"]);
    }

    #[test]
    fn a_status_change_needs_confirming_and_unknown_never_overrides() {
        let mut e = engine();
        let laser = idx(&e, "Orbital Laser");
        feed_n(&mut e, &[row(laser, 3, Status::Ready)], 2);
        let cooling = [Row { fill_bottom: 0.5, ..row(laser, 3, Status::Cooldown) }];
        assert!(!feed(&mut e, &cooling));
        assert_eq!(view(&e, 3).status, Status::Ready);
        assert!(feed(&mut e, &cooling));
        assert_eq!(view(&e, 3).status, Status::Cooldown);
        for _ in 0..5 {
            assert!(!feed(&mut e, &[row(laser, 3, Status::Unknown)]));
        }
        assert_eq!(view(&e, 3).status, Status::Cooldown);
        // a change seen once, then the old status again, does not stick
        feed(&mut e, &[row(laser, 3, Status::Unavailable)]);
        feed(&mut e, &cooling);
        feed(&mut e, &[row(laser, 3, Status::Unavailable)]);
        assert_eq!(view(&e, 3).status, Status::Cooldown);
    }

    // ---- slot ownership ----

    #[test]
    fn loadout_lists_slots_up_to_the_last_known_one() {
        let mut e = engine();
        assert!(e.loadout().is_empty());
        let (reinforce, laser) = (idx(&e, "Reinforce"), idx(&e, "Orbital Laser"));
        feed_n(&mut e, &[row(reinforce, 0, Status::Ready), row(laser, 3, Status::Ready)], 2);
        let l = e.loadout();
        assert_eq!(l.len(), 4);
        assert_eq!(l.iter().map(Option::is_some).collect::<Vec<_>>(), [true, false, false, true]);
        assert_eq!((view(&e, 0).index, view(&e, 3).index), (reinforce, laser));
        assert_eq!((view(&e, 0).fill, view(&e, 3).fill), (0.0, 0.0));
    }

    #[test]
    fn a_stratagem_seen_in_another_slot_moves_there() {
        let mut e = engine();
        let laser = idx(&e, "Orbital Laser");
        feed_n(&mut e, &[row(laser, 3, Status::Ready)], 2);
        feed_n(&mut e, &[row(laser, 4, Status::Ready)], 2);
        assert_eq!(names(&e), ["-", "-", "-", "-", "Orbital Laser"]);
    }

    #[test]
    fn another_sure_stratagem_takes_a_slot_after_four_scans() {
        let mut e = engine();
        let (sssd, upload) = (idx(&e, "SSSD Delivery"), idx(&e, "Upload Data"));
        feed_n(&mut e, &[row(sssd, 5, Status::Ready)], 2);
        let challenger = [Row { score: 0.90, ..row(upload, 5, Status::Ready) }];
        // pending reaches confirm_scans on the 2nd scan; the challenger streak then needs 4 sure readings
        for scan in 1..=4 {
            assert!(!feed(&mut e, &challenger), "scan {scan}");
            assert_eq!(view(&e, 5).index, sssd, "scan {scan}");
        }
        assert!(feed(&mut e, &challenger));
        assert_eq!(view(&e, 5).index, upload);
    }

    #[test]
    fn a_better_reading_replaces_an_unsure_one_at_once() {
        let mut e = engine();
        let (sssd, upload) = (idx(&e, "SSSD Delivery"), idx(&e, "Upload Data"));
        feed_n(&mut e, &[Row { sure: false, score: 0.7, ..row(sssd, 5, Status::Ready) }], 6);
        assert_eq!(view(&e, 5).index, sssd);
        feed_n(&mut e, &[row(upload, 5, Status::Ready)], 2);
        assert_eq!(view(&e, 5).index, upload);
    }

    #[test]
    fn an_unsure_reading_never_replaces_a_sure_one() {
        let mut e = engine();
        let (sssd, upload) = (idx(&e, "SSSD Delivery"), idx(&e, "Upload Data"));
        feed_n(&mut e, &[Row { score: 0.8, ..row(sssd, 5, Status::Ready) }], 2);
        feed_n(&mut e, &[Row { sure: false, score: 0.99, ..row(upload, 5, Status::Ready) }], 20);
        assert_eq!(view(&e, 5).index, sssd);
    }

    // ---- badges ----

    #[test]
    fn badges_follow_the_screen_and_unavailable_hides_them() {
        let mut e = engine();
        let laser = idx(&e, "Orbital Laser");
        feed_n(&mut e, &[Row { badge: Some(badge(2)), ..row(laser, 3, Status::Ready) }], 2);
        assert_eq!(view(&e, 3).badge.map(|b| b.hash), Some(2));
        assert!(feed(&mut e, &[Row { badge: Some(badge(1)), ..row(laser, 3, Status::Ready) }]), "a new count is a change");
        assert_eq!(view(&e, 3).badge.map(|b| b.hash), Some(1));
        feed(&mut e, &[row(laser, 3, Status::Ready)]);
        assert_eq!(view(&e, 3).badge.map(|b| b.hash), Some(1), "a row read without its badge keeps the last one");
        feed_n(&mut e, &[row(laser, 3, Status::Unavailable)], 2);
        let v = view(&e, 3);
        assert_eq!((v.status, v.fill, v.badge), (Status::Unavailable, 1.0, None), "no uses left: no badge, full cover");
    }

    // ---- call-ins ----

    #[test]
    fn mark_called_shows_the_slot_active() {
        let mut e = engine();
        let (reinforce, laser) = (idx(&e, "Reinforce"), idx(&e, "Orbital Laser"));
        feed_n(&mut e, &[row(reinforce, 0, Status::Ready), row(laser, 3, Status::Ready)], 2);
        assert!(e.mark_called(laser));
        assert_eq!((view(&e, 3).status, view(&e, 3).fill), (Status::Active, 0.0));
        assert_eq!(view(&e, 0).status, Status::Ready, "other slots are untouched");
        assert!(!e.mark_called(laser), "already active");
        assert!(!e.mark_called(idx(&e, "Resupply")), "not in the loadout");
    }

    #[test]
    fn a_call_in_the_game_never_shows_expires() {
        let mut e = engine();
        let laser = idx(&e, "Orbital Laser");
        feed_n(&mut e, &[row(laser, 3, Status::Ready)], 2);
        e.mark_called(laser);
        e.slots.get_mut(&3).unwrap().assumed = Some(ago(ASSUMED_FOR - 1.0));
        assert_eq!(view(&e, 3).status, Status::Active);
        e.slots.get_mut(&3).unwrap().assumed = Some(ago(ASSUMED_FOR + 1.0));
        assert_eq!((view(&e, 3).status, view(&e, 3).fill), (Status::Ready, 0.0));
    }

    #[test]
    fn an_assumed_call_in_is_not_taken_for_a_finished_one() {
        let mut e = engine();
        let (reinforce, laser) = (idx(&e, "Reinforce"), idx(&e, "Orbital Laser"));
        feed_n(&mut e, &[row(reinforce, 0, Status::Ready), row(laser, 3, Status::Ready)], 2);
        e.mark_called(laser);
        e.slots.get_mut(&3).unwrap().seen_at = ago(5.0);
        feed(&mut e, &[row(reinforce, 0, Status::Ready)]);
        assert_eq!(view(&e, 3).status, Status::Active, "still waiting for the game to show the call-in");
        // a row without a status line does not confirm it either
        feed(&mut e, &[row(laser, 3, Status::Unknown)]);
        assert!(e.slots[&3].assumed.is_some());
        // the game showing any status does
        feed(&mut e, &[row(laser, 3, Status::Active)]);
        assert!(e.slots[&3].assumed.is_none());
    }

    #[test]
    fn an_active_row_gone_from_the_hud_starts_its_cooldown() {
        let mut e = engine();
        let (reinforce, laser) = (idx(&e, "Reinforce"), idx(&e, "Orbital Laser"));
        let inbound = Row { fill_top: 0.6, landed: true, ..row(laser, 3, Status::Active) };
        feed_n(&mut e, &[row(reinforce, 0, Status::Ready), inbound], 2);
        assert_eq!(view(&e, 3).status, Status::Active);
        // gone for less than ACTIVE_GONE: still in flight
        e.slots.get_mut(&3).unwrap().seen_at = ago(ACTIVE_GONE.as_secs_f32() - 1.0);
        assert!(!feed(&mut e, &[row(reinforce, 0, Status::Ready)]));
        assert_eq!(view(&e, 3).status, Status::Active);
        // gone longer, while the HUD still shows other rows: landed, cooling down from full
        let seen = ago(ACTIVE_GONE.as_secs_f32() + 0.5);
        let s = e.slots.get_mut(&3).unwrap();
        (s.seen_at, s.lands) = (seen, Some(seen)); // last seen inbound, without a timer: landing then
        assert!(feed(&mut e, &[row(reinforce, 0, Status::Ready)]));
        let v = view(&e, 3);
        assert_eq!(v.status, Status::Cooldown);
        assert!(v.fill > 0.95, "cooldown starts full, fill {}", v.fill);
        let s = &e.slots[&3];
        assert_eq!((s.cooldown_from, s.fill_at, s.rate), (Some(seen), seen, None));
    }

    /// The ball thrown leaves the HUD until the beacon lands and "Inbound" shows: a log had 23 call-ins shown cooling
    /// down for about five seconds meanwhile, then on their way again.
    #[test]
    fn a_thrown_stratagem_out_of_the_hud_is_still_on_its_way() {
        let mut e = engine();
        let (reinforce, cannon) = (idx(&e, "Reinforce"), idx(&e, "LAS-98 Laser Cannon"));
        feed_n(&mut e, &[row(reinforce, 0, Status::Ready), row(cannon, 3, Status::Active)], 2); // "Activating"
        e.slots.get_mut(&3).unwrap().seen_at = ago(3.0);
        assert!(!feed(&mut e, &[row(reinforce, 0, Status::Ready)]));
        assert_eq!(view(&e, 3).status, Status::Active, "thrown, not landed");
        // its Inbound line never read: landed after all, once gone ACTIVATING_GONE
        let seen = ago(ACTIVATING_GONE.as_secs_f32() + 0.5);
        e.slots.get_mut(&3).unwrap().seen_at = seen;
        assert!(feed(&mut e, &[row(reinforce, 0, Status::Ready)]));
        assert_eq!((view(&e, 3).status, e.slots[&3].cooldown_from), (Status::Cooldown, Some(seen)));
    }

    #[test]
    fn an_inbound_row_gone_lands_when_its_timer_says() {
        let mut e = engine();
        let (reinforce, cannon) = (idx(&e, "Reinforce"), idx(&e, "LAS-98 Laser Cannon"));
        let inbound = Row { landed: true, timer: Some(5), ..row(cannon, 3, Status::Active) };
        feed_n(&mut e, &[row(reinforce, 0, Status::Ready), inbound], 2);
        // gone for 3 s after "Inbound T-00:05": the pod is still coming
        e.slots.get_mut(&3).unwrap().seen_at = ago(3.0);
        assert!(!feed(&mut e, &[row(reinforce, 0, Status::Ready)]));
        assert_eq!(view(&e, 3).status, Status::Active, "the timer hasn't run out");
        // past the moment the timer gave: landed then, and cooling from it
        let at = ago(0.5);
        e.slots.get_mut(&3).unwrap().lands = Some(at);
        assert!(feed(&mut e, &[row(reinforce, 0, Status::Ready)]));
        assert_eq!((view(&e, 3).status, e.slots[&3].cooldown_from), (Status::Cooldown, Some(at)));
    }

    #[test]
    fn an_active_row_is_not_inferred_finished_without_the_hud() {
        let mut e = engine();
        let laser = idx(&e, "Orbital Laser");
        feed_n(&mut e, &[row(laser, 3, Status::Active)], 2);
        e.slots.get_mut(&3).unwrap().seen_at = ago(ACTIVE_GONE.as_secs_f32() + 1.0);
        assert!(!feed(&mut e, &[]), "no rows at all: map, death camera or loading, not a landing");
        assert_eq!(view(&e, 3).status, Status::Active);
    }

    // ---- cooldown progress ----

    #[test]
    fn a_cooldown_drains_with_time_and_floors_at_one_step() {
        let mut e = engine();
        let laser = idx(&e, "Orbital Laser"); // 300 s on the wiki
        feed_n(&mut e, &[Row { fill_bottom: 0.5, ..row(laser, 3, Status::Cooldown) }], 2);
        assert!((view(&e, 3).fill - 0.5).abs() <= 1.0 / 72.0);
        e.slots.get_mut(&3).unwrap().fill_at = ago(30.0);
        let f = view(&e, 3).fill;
        assert!((f - 0.4).abs() <= 1.0 / 72.0, "0.5 - 30 s / 300 s, got {f}");
        assert_eq!((f * 72.0).fract(), 0.0, "fill is quantised to 1/72");
        // past the estimated end (5 s at 10 s for the whole), within the grace: the thinnest sliver
        e.slots.get_mut(&3).unwrap().cooldown_s = 10.0;
        e.slots.get_mut(&3).unwrap().fill_at = ago(10.0);
        assert_eq!((view(&e, 3).status, view(&e, 3).fill), (Status::Cooldown, 1.0 / 72.0));
    }

    #[test]
    fn an_unseen_cooldown_ends_after_the_grace_period() {
        let mut e = engine();
        let laser = idx(&e, "Orbital Laser");
        feed_n(&mut e, &[Row { fill_bottom: 0.5, ..row(laser, 3, Status::Cooldown) }], 2);
        e.slots.get_mut(&3).unwrap().cooldown_s = 10.0; // ends 5 s after the reading, then UNSEEN_GRACE
        e.slots.get_mut(&3).unwrap().fill_at = ago(5.0 + UNSEEN_GRACE - 1.0);
        assert_eq!(view(&e, 3).status, Status::Cooldown);
        e.slots.get_mut(&3).unwrap().fill_at = ago(5.0 + UNSEEN_GRACE + 1.0);
        assert_eq!((view(&e, 3).status, view(&e, 3).fill), (Status::Ready, 0.0));
    }

    #[test]
    fn the_drain_rate_is_measured_and_bounded_by_the_wiki_figure() {
        let mut e = engine();
        let laser = idx(&e, "Orbital Laser");
        let at = |fill| [Row { fill_bottom: fill, ..row(laser, 3, Status::Cooldown) }];
        feed_n(&mut e, &at(0.6), 2);
        assert_eq!(e.slots[&3].rate, None);
        // readings less than 3 s apart are not used
        e.slots.get_mut(&3).unwrap().fill_at = ago(1.0);
        feed(&mut e, &at(0.59));
        assert_eq!(e.slots[&3].rate, None);
        // 0.02 in 4 s: 1/200 per second, inside [wiki / 2, wiki * 2] for 300 s
        e.slots.get_mut(&3).unwrap().fill_at = ago(4.0);
        feed(&mut e, &at(0.58));
        let rate = e.slots[&3].rate.expect("rate measured");
        assert!((rate - 0.005).abs() < 1e-4, "{rate}");
        assert!((e.slots[&3].fill - 0.58).abs() < 1e-6, "the newer reading becomes the reference");
        // a drop far too fast for the wiki figure is clamped to twice the wiki rate
        e.slots.get_mut(&3).unwrap().fill_at = ago(4.0);
        feed(&mut e, &at(0.18));
        let rate = e.slots[&3].rate.unwrap();
        assert!((rate - 2.0 / 300.0).abs() < 1e-6, "{rate}");
    }

    #[test]
    fn a_cooldown_seen_whole_teaches_its_real_length() {
        let mut e = engine();
        let laser = idx(&e, "Orbital Laser");
        feed_n(&mut e, &[row(laser, 3, Status::Ready)], 2);
        feed_n(&mut e, &[Row { fill_bottom: 0.95, ..row(laser, 3, Status::Cooldown) }], 2);
        assert!(e.slots[&3].cooldown_from.is_some(), "a cooldown seen starting full is timed");
        e.slots.get_mut(&3).unwrap().cooldown_from = Some(ago(30.0));
        assert!(feed_n(&mut e, &[row(laser, 3, Status::Ready)], 2));
        let learned = e.cooldown_s(laser);
        assert!((learned - 30.0).abs() < 1.0, "{learned}");
        assert!((e.slots[&3].cooldown_s - learned).abs() < 1e-6);
    }

    #[test]
    fn a_cooldown_first_seen_half_way_is_not_timed() {
        let mut e = engine();
        let laser = idx(&e, "Orbital Laser");
        feed_n(&mut e, &[row(laser, 3, Status::Ready)], 2);
        feed_n(&mut e, &[Row { fill_bottom: 0.5, ..row(laser, 3, Status::Cooldown) }], 2);
        assert!(e.slots[&3].cooldown_from.is_none());
        feed_n(&mut e, &[row(laser, 3, Status::Ready)], 2);
        assert_eq!(e.cooldown_s(laser), 300.0);
    }

    // ---- HUD presence ----

    #[test]
    fn game_state_follows_focus_and_the_hud() {
        let mut e = engine();
        assert_eq!(e.game_state(), GameState::Missing);
        let reinforce = idx(&e, "Reinforce");
        feed(&mut e, &[row(reinforce, 0, Status::Ready)]);
        assert!(e.focused && e.last_error.is_none());
        assert_eq!(e.game_state(), GameState::Mission);
        e.last_hud = Some(ago(HUD_GRACE.as_secs_f32() + 1.0));
        assert_eq!(e.game_state(), GameState::Lobby);
        e.focused = false;
        assert_eq!(e.game_state(), GameState::Missing);
    }

    #[test]
    fn a_long_absence_of_the_hud_forgets_the_loadout() {
        let mut e = engine();
        let reinforce = idx(&e, "Reinforce");
        feed_n(&mut e, &[row(reinforce, 0, Status::Ready)], 2);
        e.last_hud = Some(ago(LOBBY_RESET.as_secs_f32() - 2.0));
        assert!(!feed(&mut e, &[]));
        assert_eq!(names(&e), ["Reinforce"], "a short gap (map, death camera) keeps the loadout");
        e.last_hud = Some(ago(LOBBY_RESET.as_secs_f32() + 1.0));
        assert!(feed(&mut e, &[]));
        assert!(e.loadout().is_empty());
        assert!(!feed(&mut e, &[]), "nothing left to forget");
    }

    // ---- the loadout screen ----

    // ---- the menu moving along during a mission ----

    const HELLBOMB: &str = "NUX-223 Hellbomb";
    const LOADOUT: [&str; 7] =
        ["Reinforce", "SoS Beacon", "Resupply", "Orbital Laser", "B-1 Supply Pack", "Eagle 500kg Bomb", "Orbital Precision Strike"];

    /// LOADOUT once the game has added the Hellbomb, which goes after Resupply.
    fn with_hellbomb() -> Vec<&'static str> {
        LOADOUT[..3].iter().chain(&[HELLBOMB]).chain(&LOADOUT[3..]).copied().collect()
    }

    /// A row of the open menu showing its arrows. Dimmed, as the game draws a row it won't take a code for, it reads
    /// as fully covered (tests/frames.rs, menu_unavailable_dimmed_row_fill).
    fn arrows(e: &Engine, name: &str, slot: usize, dimmed: bool) -> Row {
        let index = idx(e, name);
        let fill = if dimmed { 1.0 } else { 0.0 };
        Row { fill_bottom: fill, fill_top: fill, code: Some(e.matcher.catalog[index].code.clone()), ..row(index, slot, Status::Ready) }
    }

    /// The keys that would type a code that is not their stratagem's own.
    fn wrong_codes(e: &Engine) -> Vec<String> {
        let wrong = |v: &SlotView| {
            let own = &e.matcher.catalog[v.index];
            v.code.as_ref().filter(|c| !own.codes().any(|o| o == c.as_str())).map(|c| format!("{} types {c}", own.name))
        };
        e.loadout().iter().flatten().filter_map(wrong).collect()
    }

    #[test]
    fn a_stratagem_coming_into_the_closed_menu_moves_the_players_along() {
        let mut e = engine();
        let rows = menu(&e, &LOADOUT);
        feed_n(&mut e, &rows, 2);
        let (reinforce, laser, pack) = (idx(&e, "Reinforce"), idx(&e, "Orbital Laser"), idx(&e, "B-1 Supply Pack"));
        // the Supply Pack cools down, its timer read
        feed_n(&mut e, &[row(reinforce, 0, Status::Ready), cooling(pack, 4, 0.5, Some(200))], 2);
        // near an objective the game adds the Hellbomb after Resupply; the menu is closed, so nothing shows. The Laser
        // is then called in from its key, and its row shows one slot further down than the plugin has it
        assert!(e.mark_called(laser));
        let closed =
            [row(reinforce, 0, Status::Unknown), Row { landed: true, timer: Some(3), fill_top: 0.5, ..row(laser, 4, Status::Active) }];
        feed_n(&mut e, &closed, TAKEOVER_SCANS as usize);
        assert_eq!(names(&e), LOADOUT, "not on a few readings");
        feed(&mut e, &closed);
        let moved = [
            "Reinforce",
            "SoS Beacon",
            "Resupply",
            "-",
            "Orbital Laser",
            "B-1 Supply Pack",
            "Eagle 500kg Bomb",
            "Orbital Precision Strike",
        ];
        assert_eq!(names(&e), moved, "every one of the player's moved a slot down, none dropped");
        assert_eq!(view(&e, 4).status, Status::Active, "the Laser, on its way");
        let (secs, timed) = left(&e, 5);
        assert!(timed && secs > 150.0, "the Supply Pack kept its cooldown: {secs} s");
        // the Hellbomb takes the slot left for it when it shows
        let shows = [closed[0].clone(), row(idx(&e, HELLBOMB), 3, Status::Ready)];
        feed_n(&mut e, &shows, 2);
        assert_eq!(names(&e), with_hellbomb());
    }

    #[test]
    fn a_stratagem_leaving_the_closed_menu_closes_the_slots_up() {
        let mut e = engine();
        let rows = menu(&e, &with_hellbomb());
        feed_n(&mut e, &rows, 2);
        assert_eq!(names(&e), with_hellbomb());
        // away from the objective the Hellbomb leaves the menu; the Supply Pack, called in, shows one slot up
        let (reinforce, pack, resupply) = (idx(&e, "Reinforce"), idx(&e, "B-1 Supply Pack"), idx(&e, "Resupply"));
        let closed = [row(reinforce, 0, Status::Unknown), Row { fill_top: 0.5, ..row(pack, 4, Status::Active) }];
        feed_n(&mut e, &closed, 1 + TAKEOVER_SCANS as usize);
        assert_eq!(names(&e), LOADOUT, "the Hellbomb is the one that left, not the Laser the Supply Pack shows in place of");
        // a used SOS Beacon: Resupply shows one slot up, and the beacon is the one that left
        let closed = [row(reinforce, 0, Status::Unknown), Row { fill_top: 0.5, ..row(resupply, 1, Status::Active) }];
        feed_n(&mut e, &closed, 1 + TAKEOVER_SCANS as usize);
        assert_eq!(
            names(&e),
            ["Reinforce", "Resupply", "Orbital Laser", "B-1 Supply Pack", "Eagle 500kg Bomb", "Orbital Precision Strike"]
        );
    }

    #[test]
    fn a_stratagem_the_game_gives_takes_its_slot_without_dropping_the_players() {
        let mut e = engine();
        let rows = menu(&e, &LOADOUT);
        feed_n(&mut e, &rows, 2);
        // the closed HUD shows the Hellbomb as it comes in, where the plugin has the Laser
        let closed = [row(idx(&e, "Reinforce"), 0, Status::Unknown), row(idx(&e, HELLBOMB), 3, Status::Ready)];
        feed_n(&mut e, &closed, 1 + TAKEOVER_SCANS as usize);
        assert_eq!(names(&e), with_hellbomb());
    }

    #[test]
    fn typing_a_code_in_a_menu_that_moved_teaches_no_key_another_stratagems_code() {
        let mut e = engine();
        let start: Vec<Row> = LOADOUT.iter().enumerate().map(|(k, n)| arrows(&e, n, k, false)).collect();
        feed_n(&mut e, &start, CODE_CONFIRM as usize);
        let (reinforce, laser) = (idx(&e, "Reinforce"), idx(&e, "Orbital Laser"));
        // the Hellbomb comes in unseen, and the Laser, called in from its key, shows one slot down
        assert!(e.mark_called(laser));
        let inbound = Row { landed: true, timer: Some(3), fill_top: 0.5, ..row(laser, 4, Status::Active) };
        feed_n(&mut e, &[row(reinforce, 0, Status::Unknown), inbound.clone()], 1 + TAKEOVER_SCANS as usize);
        // the Precision Strike is called in from its key: while its code is typed the menu is open, and every row but
        // its own is dimmed
        let typing: Vec<Row> =
            with_hellbomb().iter().enumerate().map(|(k, n)| if k == 4 { inbound.clone() } else { arrows(&e, n, k, k != 7) }).collect();
        for read in 1..=CODE_CONFIRM + 2 {
            feed(&mut e, &typing);
            assert!(wrong_codes(&e).is_empty(), "reading {read}: {:?}", wrong_codes(&e));
        }
        assert_eq!(names(&e), with_hellbomb());
        // the Scan key afterwards, the Supply Pack cooling down
        let mut rescan: Vec<Row> = with_hellbomb().iter().enumerate().map(|(k, n)| arrows(&e, n, k, false)).collect();
        rescan[5] = cooling(idx(&e, "B-1 Supply Pack"), 5, 0.9, Some(400));
        e.menu_read(&[vec![row(reinforce, 0, Status::Unknown)], rescan.clone(), rescan]);
        assert_eq!(names(&e), with_hellbomb());
        assert_eq!(view(&e, 5).status, Status::Cooldown, "the Supply Pack, on its own key");
        assert!(wrong_codes(&e).is_empty(), "{:?}", wrong_codes(&e));
    }

    #[test]
    fn a_row_is_taken_for_its_slots_own_only_under_the_overlay() {
        let mut e = engine();
        let rows = menu(&e, &LOADOUT);
        feed_n(&mut e, &rows, 2);
        let (hellbomb, laser) = (idx(&e, HELLBOMB), idx(&e, "Orbital Laser"));
        // dimmed with its arrows showing, a row reads as covered: it is what it says
        assert_eq!(e.keep_overlaid(&[arrows(&e, HELLBOMB, 3, true)])[0].index, hellbomb);
        // cooling down where the plugin has the Laser, with the Laser read one slot down: the menu moved along
        let moved = [cooling(hellbomb, 3, 0.9, Some(60)), row(laser, 4, Status::Ready)];
        assert_eq!(e.keep_overlaid(&moved)[0].index, hellbomb);
        // alone under the overlay it is taken for the Laser, and whatever was read beside it is not the Laser's code
        let alone = [Row { code: Some("RUUD".into()), ..cooling(hellbomb, 3, 0.9, Some(60)) }];
        let kept = e.keep_overlaid(&alone);
        assert_eq!((kept[0].index, kept[0].code.clone()), (laser, None));
    }

    #[test]
    fn a_called_stratagem_read_as_another_of_the_players_keeps_its_slot() {
        let mut e = engine();
        let rows = menu(&e, &LOADOUT);
        feed_n(&mut e, &rows, 2);
        let (reinforce, laser, pack) = (idx(&e, "Reinforce"), idx(&e, "Orbital Laser"), idx(&e, "B-1 Supply Pack"));
        // the Laser is called in from its key; under the overlay its icon reads as the Supply Pack, listed next to it
        assert!(e.mark_called(laser));
        let misread = [row(reinforce, 0, Status::Unknown), Row { fill_top: 0.6, ..row(pack, 3, Status::Active) }];
        feed_n(&mut e, &misread, 2 * TAKEOVER_SCANS as usize);
        assert_eq!(names(&e), LOADOUT, "nothing moved");
        assert_eq!((view(&e, 3).status, view(&e, 4).status), (Status::Active, Status::Ready), "the Laser is the one on its way");
    }

    #[test]
    fn a_stratagem_read_twice_in_a_scan_moves_nothing() {
        let mut e = engine();
        let rows = menu(&e, &LOADOUT);
        feed_n(&mut e, &rows, 2);
        let (reinforce, pack) = (idx(&e, "Reinforce"), idx(&e, "B-1 Supply Pack"));
        // the Supply Pack at its own slot, and where the plugin has the Laser: one of the two is a misread
        let twice = [row(reinforce, 0, Status::Unknown), row(pack, 3, Status::Ready), row(pack, 4, Status::Ready)];
        feed_n(&mut e, &twice, 2 * TAKEOVER_SCANS as usize);
        assert_eq!(names(&e), LOADOUT);
        e.menu_read(&[twice.to_vec(), twice.to_vec()]);
        assert_eq!(names(&e), LOADOUT);
    }

    #[test]
    fn a_key_never_learns_another_stratagems_code_nor_one_from_an_unsure_row() {
        let mut e = engine();
        let (bomb, pack) = (idx(&e, "Eagle 500kg Bomb"), idx(&e, "B-1 Supply Pack"));
        let shown = |code: &str| Row { code: Some(code.into()), ..row(bomb, 5, Status::Ready) };
        // the Supply Pack's code on the 500kg's row: whole, cut short, with a stray arrow
        for read in [e.matcher.catalog[pack].code.clone(), "DLDUU".into(), "DLDUUDR".into()] {
            feed_n(&mut e, &[shown(&read)], CODE_CONFIRM as usize + 2);
            assert_eq!(view(&e, 5).code, None, "{read}");
        }
        // a code no stratagem has is one the game changed: taken once confirmed, on rows surely the 500kg's
        feed_n(&mut e, &[Row { sure: false, ..shown("LLRRU") }], CODE_CONFIRM as usize + 2);
        assert_eq!(view(&e, 5).code, None, "not from a row that may be another stratagem's");
        feed_n(&mut e, &[shown("LLRRU")], CODE_CONFIRM as usize);
        assert_eq!(view(&e, 5).code.as_deref(), Some("LLRRU"));
    }

    #[test]
    fn a_menu_read_takes_the_rows_that_settled_short_of_a_whole_menu() {
        let mut e = engine();
        let rows = menu(&e, &LOADOUT);
        feed_n(&mut e, &rows, 2);
        // the Hellbomb came in unseen; the Scan key reads the menu, one row of it not surely
        let mut open = menu(&e, &with_hellbomb());
        open[5].sure = false;
        assert!(e.open_menu(&open).is_none(), "no whole menu to lay out");
        assert!(e.menu_read(&[vec![row(idx(&e, "Reinforce"), 0, Status::Unknown)], open.clone(), open]));
        assert_eq!(names(&e), with_hellbomb());
    }

    #[test]
    fn a_menu_listing_a_stratagem_twice_is_no_layout() {
        let e = engine();
        let mut twice = menu(&e, &LOADOUT);
        assert!(e.open_menu(&twice).is_some());
        twice[4] = row(idx(&e, "Orbital Laser"), 4, Status::Ready);
        assert!(e.open_menu(&twice).is_none());
    }

    /// A card with these stratagems, the first three every mission's ("": a place not read).
    fn card(e: &Engine, names: &[&str]) -> Card {
        let slots: Vec<_> = names.iter().map(|n| (!n.is_empty()).then(|| (idx(e, n), true))).collect();
        Card { loadout: slots.len().min(crate::matcher::CARD_COMMON), slots }
    }

    fn menu(e: &Engine, names: &[&str]) -> Vec<Row> {
        names.iter().enumerate().map(|(k, n)| row(idx(e, n), k, Status::Ready)).collect()
    }

    #[test]
    fn a_cooldown_never_reads_back_to_active_and_counts_from_its_start() {
        let mut e = engine();
        let barrage = idx(&e, "Orbital 120mm HE Barrage");
        feed_n(&mut e, &[Row { fill_top: 1.0, ..row(barrage, 3, Status::Active) }], 2);
        feed_n(&mut e, &[Row { fill_bottom: 1.0, ..row(barrage, 3, Status::Cooldown) }], 2);
        assert_eq!(view(&e, 3).status, Status::Cooldown);
        // the icon stays covered: read as on its way again, it stays cooling
        feed_n(&mut e, &[Row { fill_top: 1.0, ..row(barrage, 3, Status::Active) }], 4);
        assert_eq!(view(&e, 3).status, Status::Cooldown);
        // no timer read and a fill that never drains: the end is the cooldown's start plus its length
        let (left, timed) = left(&e, 3);
        let length = e.cooldown_s(barrage);
        assert!(!timed && (left - length).abs() < 2.0, "{left} s left of a {length} s cooldown");
    }

    #[test]
    fn an_unreadable_line_between_two_cooldown_readings_doesnt_hold_the_change_back() {
        let mut e = engine();
        let napalm = idx(&e, "Orbital Napalm Barrage");
        feed_n(&mut e, &[Row { fill_top: 1.0, ..row(napalm, 3, Status::Active) }], 2);
        let cooling = Row { fill_bottom: 1.0, timer: Some(213), ..row(napalm, 3, Status::Cooldown) };
        let unreadable = Row { fill_bottom: 1.0, ..row(napalm, 3, Status::Unknown) };
        feed(&mut e, std::slice::from_ref(&cooling));
        feed(&mut e, std::slice::from_ref(&unreadable));
        feed(&mut e, std::slice::from_ref(&cooling));
        assert_eq!(view(&e, 3).status, Status::Cooldown);
    }

    #[test]
    fn an_open_menu_read_short_of_busy_slots_keeps_them() {
        let mut e = engine();
        let all = ["Reinforce", "SoS Beacon", "Resupply", "Orbital Precision Strike", "Orbital Laser", "Orbital 120mm HE Barrage"];
        let (whole, first_four) = (menu(&e, &all), menu(&e, &all[..4]));
        let (reinforce, laser, barrage) = (idx(&e, "Reinforce"), idx(&e, "Orbital Laser"), idx(&e, "Orbital 120mm HE Barrage"));
        feed_n(&mut e, &whole, 2);
        feed_n(&mut e, &[row(reinforce, 0, Status::Ready), cooling(laser, 4, 1.0, Some(200)), cooling(barrage, 5, 1.0, Some(150))], 2);
        // the open menu again, its covered rows unread: the reading stops after the Precision Strike
        feed_n(&mut e, &first_four, 3);
        assert_eq!(names(&e), all);
        assert_eq!((view(&e, 4).status, view(&e, 5).status), (Status::Cooldown, Status::Cooldown));
        // a ready slot past the reading does go, as a used SOS Beacon leaving the menu would
        let mut e = engine();
        feed_n(&mut e, &whole, 2);
        feed_n(&mut e, &first_four, 3);
        assert_eq!(names(&e), all[..4]);
    }

    #[test]
    fn the_loadout_card_fills_the_slots_unavailable_in_menu_order() {
        let mut e = engine();
        let c = card(&e, &["Reinforce", "SoS Beacon", "Resupply", "Orbital Laser"]);
        assert!(e.prefill(&c));
        assert_eq!(names(&e), ["Reinforce", "SoS Beacon", "Resupply", "Orbital Laser"]);
        assert!((0..4).all(|k| view(&e, k).status == Status::Unavailable), "nothing can be called in before the mission");
        assert_eq!(e.mission_slots(), 0);
        assert!(!e.prefill(&c), "the same card again changes nothing");
        assert!(e.prefill(&card(&e, &["Reinforce", "SoS Beacon", "Resupply", "Eagle Airstrike"])), "the player picks another");
        assert_eq!(names(&e)[3], "Eagle Airstrike");
        assert!(!e.prefill(&card(&e, &[])));
    }

    #[test]
    fn the_mission_takes_over_the_prefilled_slots() {
        let mut e = engine();
        e.prefill(&card(&e, &["Reinforce", "SoS Beacon", "Resupply", "Orbital Laser"]));
        let (reinforce, railcannon) = (idx(&e, "Reinforce"), idx(&e, "Orbital Railcannon Strike"));
        // the closed HUD shows Reinforce: confirmed, with its status as read
        feed_n(&mut e, &[row(reinforce, 0, Status::Ready)], 2);
        assert_eq!((e.mission_slots(), view(&e, 0).status), (1, Status::Ready));
        assert_eq!(view(&e, 3).status, Status::Unknown, "not seen in the mission yet: no longer unavailable once the HUD is up");
        // another stratagem read where the card said otherwise replaces it
        feed_n(&mut e, &[row(railcannon, 3, Status::Ready)], 2);
        assert_eq!(names(&e)[3], "Orbital Railcannon Strike");
        assert!(!e.prefill(&card(&e, &["Reinforce"])), "slots read in a mission are never prefilled over");
    }

    #[test]
    fn the_games_key_bindings_replace_those_set_by_hand_when_followed() {
        let keys =
            GameKeys { menu_key: Some("lctrl".into()), menu_mode: Some("toggle".into()), up: Some("up".into()), ..GameKeys::default() };
        let by_hand = Config { menu_key: "x".into(), up: "i".into(), down: "k".into(), ..Config::default() };
        let c = by_hand.clone().with_game_keys(Some(&keys));
        assert_eq!((c.menu_key.as_str(), c.menu_mode.as_str(), c.up.as_str()), ("lctrl", "toggle", "up"));
        assert_eq!(c.down, "k", "one the game's settings don't give stays as set");
        let c = Config { read_game_settings: false, ..by_hand.clone() }.with_game_keys(Some(&keys));
        assert_eq!((c.menu_key.as_str(), c.menu_mode.as_str(), c.up.as_str()), ("x", "hold", "i"));
        assert_eq!(by_hand.clone().with_game_keys(None).menu_key, "x");
    }

    #[test]
    fn the_games_hud_settings_are_followed_unless_set_by_hand() {
        let mut e = engine();
        let auto = Config { icon_scale: 1.25, hud_curve: "0.3".into(), ..Config::default() };
        let by_hand = Config { read_game_settings: false, ..auto.clone() };
        // no settings file: the scale and the curve are the ones set by hand, until a scale is found on screen
        assert_eq!((e.icon_scale(&auto), e.hud_curve(&auto)), (1.25, 0.3));
        e.hud_scale = Some(0.86);
        assert_eq!(e.icon_scale(&auto), 0.86);
        assert!(!e.hud_values(&auto).0);
        e.settings.hud = Some(GameHud { scale: 0.9 * 1.1, curve: 0.7 });
        let (file, scale, curve) = e.hud_values(&auto);
        assert!(file && (scale - 0.99).abs() < 1e-9 && curve == 0.7, "{scale} {curve}");
        assert!((e.icon_scale(&auto) - 1.1).abs() < 1e-9);
        assert_eq!((e.icon_scale(&by_hand), e.hud_curve(&by_hand)), (1.25, 0.3));
        assert_eq!(e.hud_curve(&Config { hud_curve: "auto".into(), ..by_hand }), 0.0, "auto, of an earlier build: flat");
    }

    #[test]
    fn a_hud_scale_is_taken_once_read_twice_and_icon_scale_set_by_hand_wins() {
        let mut e = engine();
        let auto = Config::default();
        assert!(!e.note_hud_scale(Some(0.85)), "a single reading");
        assert!(!e.note_hud_scale(None));
        assert!(!e.note_hud_scale(Some(0.85)), "not twice in a row");
        assert!(e.note_hud_scale(Some(0.86)));
        assert_eq!(e.icon_scale(&auto), 0.86);
        assert!(!e.note_hud_scale(None) && !e.note_hud_scale(None), "nothing found keeps it");
        assert_eq!(e.icon_scale(&auto), 0.86);
        let by_hand = Config { read_game_settings: false, icon_scale: 1.25, ..Config::default() };
        assert_eq!(e.icon_scale(&by_hand), 1.25);
        assert!(!e.note_hud_scale(Some(1.0)) && e.note_hud_scale(Some(1.0)), "back to the default");
        assert_eq!(e.icon_scale(&auto), 1.0);
        let mut fresh = engine();
        assert!(!fresh.note_hud_scale(Some(1.0)) && !fresh.note_hud_scale(Some(1.0)), "the default needs no change");
    }

    #[test]
    fn a_stratagem_under_the_overlay_keeps_its_slot() {
        let mut e = engine();
        let (precision, artillery) = (idx(&e, "Orbital Precision Strike"), idx(&e, "SEAF Artillery"));
        feed_n(&mut e, &[row(precision, 3, Status::Ready)], 2);
        // called in: the overlay comes down from the top, and the icon under it reads as another stratagem
        let misread = Row { fill_top: 0.6, ..row(artillery, 3, Status::Active) };
        feed_n(&mut e, &[misread], TAKEOVER_SCANS as usize + 2);
        assert_eq!(names(&e)[3], "Orbital Precision Strike");
        // a stratagem that comes in clean still takes the slot
        feed_n(&mut e, &[row(artillery, 3, Status::Ready)], TAKEOVER_SCANS as usize + 2);
        assert_eq!(names(&e)[3], "SEAF Artillery");
    }

    #[test]
    fn a_prefilled_slot_says_so_and_a_call_in_leaves_it_as_it_is() {
        let mut e = engine();
        e.prefill(&card(&e, &["Reinforce", "SoS Beacon", "Resupply", "Orbital Laser"]));
        assert!(view(&e, 3).prefilled);
        assert!(!e.mark_called(idx(&e, "Orbital Laser")), "nothing on screen would end the assumed call-in");
        assert_eq!(view(&e, 3).status, Status::Unavailable);
        let reinforce = idx(&e, "Reinforce");
        feed_n(&mut e, &[row(reinforce, 0, Status::Ready)], 2);
        assert!(!view(&e, 0).prefilled, "read in the mission");
    }

    #[test]
    fn the_open_menu_drops_prefilled_slots_it_does_not_list() {
        let mut e = engine();
        e.prefill(&card(&e, &["Reinforce", "SoS Beacon", "Resupply", "Call In Super Destroyer", "Orbital Laser"]));
        assert!(e.menu_read(&[menu(&e, &["Reinforce", "SoS Beacon", "Resupply", "Orbital Laser"])]));
        assert_eq!(names(&e), ["Reinforce", "SoS Beacon", "Resupply", "Orbital Laser"]);
        assert_eq!(e.mission_slots(), 4);
        assert!((0..4).all(|k| view(&e, k).status == Status::Ready));
        // a closed menu (a row or two) says nothing about the slots it does not show
        let mut e = engine();
        e.prefill(&card(&e, &["Reinforce", "SoS Beacon", "Resupply", "Orbital Laser"]));
        e.menu_read(&[menu(&e, &["Reinforce"])]);
        assert_eq!(names(&e), ["Reinforce", "SoS Beacon", "Resupply", "Orbital Laser"]);
    }

    #[test]
    fn the_menu_has_settled_once_two_readings_agree_on_its_rows() {
        let e = engine();
        let open = menu(&e, &["Reinforce", "SoS Beacon", "Resupply", "Orbital Laser"]);
        assert!(!menu_settled(None, &open), "one reading is not enough");
        assert!(menu_settled(Some(&open), &open));
        assert!(!menu_settled(Some(&open[..3]), &open), "a row still sliding in");
        assert!(!menu_settled(Some(&open[..3]), &open[..3]), "too few rows: the closed HUD");
        let mut unread = open.clone();
        unread[3].status = Status::Unknown;
        assert!(!menu_settled(Some(&unread), &unread), "a status line not read yet");
        let mut moved = open.clone();
        moved[3].slot = 4;
        assert!(!menu_settled(Some(&moved), &open));
    }

    #[test]
    fn the_card_read_twice_fills_the_slots_and_announces_a_mission() {
        let mut e = engine();
        assert!(!e.mission_expected());
        let c = card(&e, &["Reinforce", "SoS Beacon", "Resupply"]);
        assert!(!e.take_card(Some(c.clone())), "one reading is not enough");
        assert!(e.mission_expected(), "the loadout screen is on: a mission is coming");
        assert!(e.take_card(Some(c.clone())));
        assert_eq!(names(&e), ["Reinforce", "SoS Beacon", "Resupply"]);
        assert!(!e.take_card(None) && !e.take_card(Some(c.clone())), "a gap starts the count again");
        assert!(e.mission_expected());
        e.card_seen = Some(ago(MISSION_EXPECTED.as_secs_f32() + 1.0));
        assert!(!e.mission_expected(), "too long ago");
    }

    #[test]
    fn the_open_menu_moves_the_slots_along_when_a_mission_hands_out_a_stratagem() {
        let mut e = engine();
        let before = ["Reinforce", "Resupply", "Orbital Laser", "LAS-99 Quasar Cannon", "AX/LAS-5 Rover", "EXO-49 Emancipator Exosuit"];
        let rows = menu(&e, &before);
        feed_n(&mut e, &rows, 2);
        assert_eq!(names(&e), before);
        // the Quasar Cannon cools down, its timer read
        let quasar = idx(&e, "LAS-99 Quasar Cannon");
        let reinforce = idx(&e, "Reinforce");
        feed_n(&mut e, &[row(reinforce, 0, Status::Ready), cooling(quasar, 3, 0.5, Some(120))], 2);
        assert_eq!(view(&e, 3).status, Status::Cooldown);
        // SEAF Artillery comes in after Resupply: everything after it moves along at once, keeping its state
        let after = [
            "Reinforce",
            "Resupply",
            "SEAF Artillery",
            "Orbital Laser",
            "LAS-99 Quasar Cannon",
            "AX/LAS-5 Rover",
            "EXO-49 Emancipator Exosuit",
        ];
        let mut rows = menu(&e, &after);
        rows[4] = cooling(quasar, 4, 0.5, Some(118));
        assert!(!feed(&mut e, &rows) || names(&e) == before, "one reading of the new layout is not enough");
        assert!(feed(&mut e, &rows));
        assert_eq!(names(&e), after);
        let (left, timed) = left(&e, 4);
        assert!(timed && left > 100.0, "the Quasar Cannon kept its cooldown: {left} s");
        // a used SOS Beacon leaves the menu: the slots close up
        let mut e = engine();
        let with_sos = ["Reinforce", "SoS Beacon", "Resupply", "Orbital Laser", "LAS-99 Quasar Cannon"];
        let rows = menu(&e, &with_sos);
        feed_n(&mut e, &rows, 2);
        let without = ["Reinforce", "Resupply", "Orbital Laser", "LAS-99 Quasar Cannon"];
        let rows = menu(&e, &without);
        feed_n(&mut e, &rows, 2);
        assert_eq!(names(&e), without);
    }

    #[test]
    fn notices_of_the_closed_hud_lay_nothing_out() {
        let mut e = engine();
        let open = ["Reinforce", "SoS Beacon", "Resupply", "Orbital Laser", "LAS-99 Quasar Cannon"];
        let rows = menu(&e, &open);
        feed_n(&mut e, &rows, 2);
        // the closed HUD: Reinforce, and a notice of the Quasar Cannon at its own place, with a gap before it
        let closed = [row(idx(&e, "Reinforce"), 0, Status::Unknown), row(idx(&e, "LAS-99 Quasar Cannon"), 4, Status::Ready)];
        feed_n(&mut e, &closed, 3);
        assert_eq!(names(&e), open, "a closed HUD is no layout");
        // rows not read surely are no layout either
        let mut unsure = menu(&e, &["Reinforce", "Resupply", "Orbital Laser", "LAS-99 Quasar Cannon"]);
        unsure.iter_mut().for_each(|r| r.sure = false);
        feed_n(&mut e, &unsure, 2);
        assert_eq!(names(&e)[1], "SoS Beacon");
    }

    #[test]
    fn what_the_player_chose_outlasts_the_card_until_the_next_one() {
        let mut e = engine();
        let c = card(&e, &["Reinforce", "SoS Beacon", "Resupply", "Orbital Laser", "LIFT-182 Warp Pack"]);
        e.take_card(Some(c.clone()));
        assert!(e.chosen().is_empty(), "one reading is not enough");
        e.take_card(Some(c));
        let want = vec![Some(idx(&e, "Orbital Laser")), Some(idx(&e, "LIFT-182 Warp Pack"))];
        assert_eq!(e.chosen(), want);
        // the loadout screen goes (hellpod, loading): the card reads as nothing, the choice stays
        e.take_card(None);
        assert_eq!(e.chosen(), want);
        e.clear();
        assert_eq!(e.chosen(), want, "the Clear key leaves the loadout chosen");
        // issue #43: no HUD for long, which the map or a death can do mid-mission, clears the slots but not the choice
        let reinforce = idx(&e, "Reinforce");
        feed_n(&mut e, &[row(reinforce, 0, Status::Ready)], 2);
        e.last_hud = Some(ago(LOBBY_RESET.as_secs_f32() + 1.0));
        assert!(feed(&mut e, &[]), "the slots go");
        assert!(e.loadout().is_empty());
        assert_eq!(e.chosen(), want);
        // the next card replaces it
        let c = card(&e, &["Reinforce", "SoS Beacon", "Resupply", "LAS-98 Laser Cannon"]);
        e.take_card(Some(c.clone()));
        e.take_card(Some(c));
        assert_eq!(e.chosen(), [Some(idx(&e, "LAS-98 Laser Cannon"))]);
    }

    #[test]
    fn a_card_place_not_read_leaves_the_others_where_they_are() {
        let mut e = engine();
        let c = card(&e, &["Reinforce", "", "Resupply", "Orbital Laser", "", "LIFT-182 Warp Pack"]);
        e.take_card(Some(c.clone()));
        assert!(e.take_card(Some(c)));
        assert_eq!(names(&e), ["Reinforce", "-", "Resupply", "Orbital Laser", "-", "LIFT-182 Warp Pack"]);
        assert_eq!(e.chosen(), [Some(idx(&e, "Orbital Laser")), None, Some(idx(&e, "LIFT-182 Warp Pack"))]);
    }

    #[test]
    fn a_loadout_screen_left_without_a_mission_is_forgotten() {
        let mut e = engine();
        let c = card(&e, &["Reinforce", "SoS Beacon", "Resupply", "Orbital Laser", "LIFT-182 Warp Pack"]);
        e.take_card(Some(c.clone()));
        e.take_card(Some(c));
        e.take_card(None);
        // the hellpod and the loading screen show neither the card nor the HUD: the loadout stays through them
        e.card_seen = Some(ago(CARD_KEPT.as_secs_f32() - 5.0));
        assert!(!feed(&mut e, &[]));
        assert_eq!(e.loadout().len(), 5);
        // longer than any drop: the player went back to the ship
        e.card_seen = Some(ago(CARD_KEPT.as_secs_f32() + 1.0));
        assert!(feed(&mut e, &[]), "the keys change");
        assert!(e.loadout().is_empty() && e.chosen().is_empty());
    }

    #[test]
    fn a_code_read_gets_the_catalog_code_it_fits_or_stands_as_read() {
        let sssd = ["DDDUU", "DDDDDUU"];
        assert_eq!(code_from_read("DDDUU", &sssd).as_deref(), Some("DDDUU"));
        assert_eq!(code_from_read("DDDDDUU", &sssd).as_deref(), Some("DDDDDUU"), "its other code");
        assert_eq!(code_from_read("DDDDD", &sssd).as_deref(), Some("DDDDDUU"), "cut short, fitting one only");
        assert_eq!(code_from_read("DDD", &sssd), None, "cut short before the two part");
        assert_eq!(code_from_read("RDURDL", &["RDURD"]).as_deref(), Some("RDURD"), "a stray arrow past the end");
        assert_eq!(code_from_read("UDDUUDDU", &["UDDUUDDUU"]).as_deref(), Some("UDDUUDDUU"), "9 arrows read to the capture's edge");
        assert_eq!(code_from_read("LLRRU", &["RDURD"]).as_deref(), Some("LLRRU"), "a code the catalog doesn't know");
        assert_eq!(code_from_read("LLRRUUDD", &["RDURD"]), None, "unknown and at the capture's edge: it may go on");
        assert_eq!(code_from_read("LR", &["RDURD"]), None, "too short to be a code");
    }

    #[test]
    fn a_code_read_on_the_menu_is_typed_once_confirmed() {
        let mut e = engine();
        let sssd = idx(&e, "SSSD Delivery");
        let shown = |code: &str| Row { code: Some(code.into()), ..row(sssd, 0, Status::Ready) };
        feed_n(&mut e, &[row(sssd, 0, Status::Ready)], 3);
        assert_eq!(view(&e, 0).code, None, "no code read: the key types the catalog's");
        feed_n(&mut e, &[shown("DDDDDUU")], CODE_CONFIRM as usize - 1);
        assert_eq!(view(&e, 0).code, None, "not read often enough yet");
        assert!(feed(&mut e, &[shown("DDDDDUU")]), "the code confirmed changes the key");
        assert_eq!(view(&e, 0).code.as_deref(), Some("DDDDDUU"), "SSSD's other code, as the menu shows it");
        feed(&mut e, &[shown("DDDDDU")]);
        assert_eq!(view(&e, 0).code.as_deref(), Some("DDDDDUU"), "one stray reading changes nothing");
        feed_n(&mut e, &[shown("DDDUU")], CODE_CONFIRM as usize);
        assert_eq!(view(&e, 0).code, None, "the main code confirmed: the catalog's again");
    }

    #[test]
    fn a_loadout_read_after_a_mission_stays() {
        let mut e = engine();
        let reinforce = idx(&e, "Reinforce");
        feed_n(&mut e, &[row(reinforce, 0, Status::Ready)], 2);
        e.last_hud = Some(ago(LOBBY_RESET.as_secs_f32() + 1.0));
        assert!(feed(&mut e, &[]), "the mission is over");
        assert!(e.prefill(&card(&e, &["Reinforce", "SoS Beacon"])));
        assert!(!feed(&mut e, &[]));
        assert_eq!(names(&e), ["Reinforce", "SoS Beacon"]);
    }

    #[test]
    fn clear_forgets_slots_and_pending_readings() {
        let mut e = engine();
        let (reinforce, laser) = (idx(&e, "Reinforce"), idx(&e, "Orbital Laser"));
        feed_n(&mut e, &[row(reinforce, 0, Status::Ready)], 2);
        feed(&mut e, &[row(laser, 3, Status::Ready)]);
        e.clear();
        assert!(e.loadout().is_empty() && e.pending.is_empty());
        feed(&mut e, &[row(laser, 3, Status::Ready)]);
        assert!(e.loadout().is_empty(), "the reading before clear() does not count");
        feed(&mut e, &[row(laser, 3, Status::Ready)]);
        assert_eq!(names(&e), ["-", "-", "-", "Orbital Laser"]);
    }

    // ---- real frames through the engine ----

    #[test]
    fn loadout_from_real_frames() {
        let mut e = engine();
        let (x0, y0, x1, y1) = column_box(2560, 1440, 1.0);
        let read = |e: &mut Engine, name: &str| {
            let col = Img::load_png(&Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/{name}.png"))).expect(name);
            assert_eq!((col.w, col.h), (x1 - x0, y1 - y0));
            e.matcher.read_rows(&col, 1440, (x0, y0), 1.0)
        };
        // both read before any is fed: a read takes over a second in a slow test build, and time counts once fed
        let open = read(&mut e, "menu_open");
        let closed = read(&mut e, "menu_closed");
        let fed = Instant::now(); // the timers are read from here on
        feed_n(&mut e, &open, 2);
        assert_eq!(
            names(&e),
            ["Reinforce", "SoS Beacon", "Resupply", "Orbital Laser", "LAS-99 Quasar Cannon", "LIFT-182 Warp Pack", "M-102 Gunner FRV"]
        );
        let statuses: Vec<Status> = e.loadout().iter().flatten().map(|v| v.status).collect();
        use Status::*;
        assert_eq!(statuses, [Ready, Ready, Ready, Active, Cooldown, Cooldown, Ready]);
        // the menu closes: the closed HUD only lists Reinforce, and the Orbital Laser (impact) drops out
        feed(&mut e, &closed);
        assert_eq!(view(&e, 3).status, Active);
        assert_eq!(view(&e, 0).status, Ready, "a row without a status line keeps its status");
        e.slots.get_mut(&3).unwrap().seen_at = ago(ACTIVE_GONE.as_secs_f32() + 0.5);
        assert!(feed(&mut e, &closed));
        assert_eq!(view(&e, 3).status, Cooldown);
        assert_eq!(e.loadout().len(), 7, "slots off screen are remembered");
        // the timers read on menu_open drive the countdowns: Quasar Cannon T-04:50, Warp Pack T-04:48, at most a
        // rounding more, less the time gone since they were read (the reads above take seconds in a slow test build)
        for (k, shown) in [(4, 290.0), (5, 288.0)] {
            let (secs, timed) = left(&e, k);
            let (most, least) = (shown + TIMER_ROUNDING, shown + TIMER_ROUNDING - fed.elapsed().as_secs_f32());
            assert!(timed && secs <= most + 0.05 && secs >= least - 0.05, "slot {k}: {secs} s left, {least}..{most} expected");
        }
    }

    // ---- cooldown timers ----

    fn cooling(index: usize, slot: usize, fill: f32, timer: Option<u32>) -> Row {
        Row { fill_bottom: fill, timer, ..row(index, slot, Status::Cooldown) }
    }

    /// Seconds until slot `k` is expected to be ready, and whether a timer says so.
    fn left(e: &Engine, k: usize) -> (f32, bool) {
        let r = view(e, k).ready.unwrap_or_else(|| panic!("slot {k} has no end: {:?}", view(e, k)));
        (r.at.saturating_duration_since(Instant::now()).as_secs_f32(), r.timed)
    }

    /// Let `secs` seconds pass for slot `k`: every moment it remembers moves that far into the past.
    fn pass(e: &mut Engine, k: usize, secs: f32) {
        let back = |t: Instant| t.checked_sub(Duration::from_secs_f32(secs)).expect("system uptime shorter than the simulated wait");
        let s = e.slots.get_mut(&k).unwrap();
        (s.fill_at, s.seen_at) = (back(s.fill_at), back(s.seen_at));
        s.ends = s.ends.map(|(lo, hi)| (back(lo), back(hi)));
        s.cooldown_from = s.cooldown_from.map(back);
        s.assumed = s.assumed.map(back);
    }

    /// Seen live: "Cooldown T-00:09" over a 1 px fill read as about 1% of a 300 s cooldown. The fill
    /// alone said 3 s left; the timer keeps the key cooling until its end, and the fill drawn does not
    /// reach zero before.
    #[test]
    fn a_timer_read_near_the_end_keeps_the_slot_cooling_until_it_runs_out() {
        let mut e = engine();
        let laser = idx(&e, "Orbital Laser");
        feed_n(&mut e, &[cooling(laser, 3, 0.01, Some(9))], 2);
        let (secs, timed) = left(&e, 3);
        assert!(timed && (secs - (9.0 + TIMER_ROUNDING)).abs() < 0.1, "{secs} s left");
        for t in [3.0, 6.0, 9.5, 9.9] {
            let elapsed = 9.0 + TIMER_ROUNDING - left(&e, 3).0;
            pass(&mut e, 3, t - elapsed);
            let v = view(&e, 3);
            assert_eq!(v.status, Status::Cooldown, "{t} s after the reading");
            assert!(v.fill > 0.0, "the fill is still drawn {t} s after the reading");
        }
        pass(&mut e, 3, 0.2);
        let v = view(&e, 3);
        assert_eq!((v.status, v.ready), (Status::Ready, None), "the timer has run out");
    }

    #[test]
    fn without_a_timer_the_end_is_estimated_from_the_fill() {
        let mut e = engine();
        let laser = idx(&e, "Orbital Laser"); // 300 s on the wiki
        feed_n(&mut e, &[cooling(laser, 3, 0.5, None)], 2);
        let (secs, timed) = left(&e, 3);
        assert!(!timed && (secs - 150.0).abs() < 0.5, "{secs} s left");
        assert_eq!(e.slots[&3].ends, None);
    }

    #[test]
    fn a_cooldown_seen_starting_learns_its_length_from_the_timer() {
        let mut e = engine();
        let laser = idx(&e, "Orbital Laser");
        feed_n(&mut e, &[row(laser, 3, Status::Ready)], 2);
        feed_n(&mut e, &[cooling(laser, 3, 0.95, Some(290))], 2);
        let length = 290.0 + TIMER_ROUNDING;
        assert!((e.cooldown_s(laser) - length).abs() < 0.1, "{}", e.cooldown_s(laser));
        assert!((view(&e, 3).fill - 1.0).abs() <= 1.0 / 72.0, "a cooldown just started is full");
        // 100 s on, the timer agrees with the length learned
        pass(&mut e, 3, 100.0);
        feed(&mut e, &[cooling(laser, 3, 0.6, Some(190))]);
        assert!((e.cooldown_s(laser) - length).abs() < 0.1, "{}", e.cooldown_s(laser));
        let v = view(&e, 3);
        assert!((v.fill - (190.0 + TIMER_ROUNDING) / length).abs() <= 1.0 / 72.0, "{}", v.fill);
    }

    #[test]
    fn a_fill_never_sets_the_length() {
        let mut e = engine();
        let laser = idx(&e, "Orbital Laser");
        // first seen half way through, whatever its fill reads: no start seen, so the wiki's length stays
        for fill in [0.3, 0.6, 1.0] {
            let mut e = engine();
            feed_n(&mut e, &[cooling(laser, 3, fill, Some(120))], 2);
            assert_eq!(e.cooldown_s(laser), 300.0, "fill {fill}");
            let (secs, timed) = left(&e, 3);
            assert!(timed && (secs - (120.0 + TIMER_ROUNDING)).abs() < 0.1, "the end follows the timer");
            assert!((view(&e, 3).fill - (120.0 + TIMER_ROUNDING) / 300.0).abs() <= 1.0 / 72.0, "fill {fill}");
        }
        // a timer longer than the length known: the key is full, never over
        feed_n(&mut e, &[cooling(laser, 3, 0.6, Some(400))], 2);
        assert!((view(&e, 3).fill - 1.0).abs() <= 1.0 / 72.0);
    }

    /// Seen live: a Gunner FRV with 468 s of its 480 s left read as 63% covered (its white car and bullets look
    /// the same under the cream fill); the length was taken as 468 / 0.63 = 743 s and the key showed 62%.
    #[test]
    fn a_low_fill_reading_does_not_shrink_the_key() {
        let mut e = engine();
        let frv = idx(&e, "M-102 Gunner FRV");
        assert_eq!(e.cooldown_s(frv), 480.0);
        feed_n(&mut e, &[cooling(frv, 6, 0.63, Some(468))], 2);
        assert_eq!(e.cooldown_s(frv), 480.0);
        let f = view(&e, 6).fill;
        assert!((f - (468.0 + TIMER_ROUNDING) / 480.0).abs() <= 1.0 / 72.0, "{f}");
    }

    #[test]
    fn a_call_in_seen_on_its_way_then_cooling_starts_its_cooldown() {
        let mut e = engine();
        let frv = idx(&e, "M-102 Gunner FRV");
        feed_n(&mut e, &[row(frv, 6, Status::Active)], 2);
        // its fill reads low, but the cooldown has just started: the timer gives its length
        feed_n(&mut e, &[cooling(frv, 6, 0.63, Some(431))], 2);
        let length = 431.0 + TIMER_ROUNDING;
        assert!((e.cooldown_s(frv) - length).abs() < 0.5, "{}", e.cooldown_s(frv));
        assert!((view(&e, 6).fill - 1.0).abs() <= 1.0 / 72.0, "a cooldown just started is full");
    }

    #[test]
    fn readings_narrow_the_end_and_one_that_does_not_fit_starts_afresh() {
        let mut e = engine();
        let laser = idx(&e, "Orbital Laser");
        feed_n(&mut e, &[cooling(laser, 3, 0.2, Some(20))], 2);
        let first = view(&e, 3).ready.unwrap().at;
        // the same second, read again: nothing new, so the view, and the key, stay as they are
        pass(&mut e, 3, 0.4);
        let before = e.loadout();
        assert!(!feed(&mut e, &[cooling(laser, 3, 0.2, Some(20))]));
        assert_eq!(e.loadout(), before, "no repaint");
        // the shown second changes 0.7 s after the first reading: the end is 20 s after that change
        pass(&mut e, 3, 0.3);
        feed(&mut e, &[cooling(laser, 3, 0.2, Some(19))]);
        let (secs, _) = left(&e, 3);
        assert!((secs - 20.0).abs() < 0.05, "{secs} s left");
        let moved = first.checked_sub(Duration::from_secs_f32(0.7)).unwrap().saturating_duration_since(view(&e, 3).ready.unwrap().at);
        assert!((moved.as_secs_f32() - 0.3).abs() < 0.05, "the end came 0.3 s closer, {moved:?}");
        // a reading that fits none of that: a new countdown
        feed(&mut e, &[cooling(laser, 3, 0.9, Some(50))]);
        let (secs, timed) = left(&e, 3);
        assert!(timed && (secs - (50.0 + TIMER_ROUNDING)).abs() < 0.05, "{secs} s left");
    }

    #[test]
    fn a_new_status_forgets_the_timer_and_inbound_timers_are_not_cooldowns() {
        let mut e = engine();
        let laser = idx(&e, "Orbital Laser");
        feed_n(&mut e, &[cooling(laser, 3, 0.2, Some(20))], 2);
        feed_n(&mut e, &[row(laser, 3, Status::Ready)], 2);
        assert_eq!((view(&e, 3).status, view(&e, 3).ready, e.slots[&3].ends), (Status::Ready, None, None));
        feed_n(&mut e, &[Row { timer: Some(7), fill_top: 0.2, ..row(laser, 3, Status::Active) }], 2);
        assert_eq!((view(&e, 3).status, view(&e, 3).ready, e.slots[&3].ends), (Status::Active, None, None));
        feed_n(&mut e, &[cooling(laser, 3, 0.95, None)], 2);
        assert!(!left(&e, 3).1, "a cooldown without a timer on screen is an estimate");
    }
}
