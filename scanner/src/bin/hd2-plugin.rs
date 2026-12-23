//! Stream Deck plugin process: launched by Stream Deck, scans the game on a worker thread and
//! keeps the keys in sync with the stratagem loadout. Writes hd2-plugin.log next to the exe.
//! Its data (the stratagem list, the icons and the status pictures) is built into the exe: under the
//! Elgato Marketplace's DRM a plugin cannot read its own files.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Write as _;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use streamdeck_rs::{ImagePayload, LogMessagePayload, Message, MessageOut, StreamDeckSocket, Target, TitlePayload};
use tokio::sync::mpsc;

use hd_scanner::capture::{Source, set_dpi_aware};
use hd_scanner::data::Data;
use hd_scanner::engine::{self, Config, Engine, GameState, SlotView, Status};
use hd_scanner::img::Img;
use hd_scanner::matcher::{ICON_SIZE, Matcher};

const SLOT: &str = "com.xiaodoudou.helldivers2-stratagems.slot";
const SCAN: &str = "com.xiaodoudou.helldivers2-stratagems.rescan";
const CLEAR: &str = "com.xiaodoudou.helldivers2-stratagems.clear";
const SETUP: &str = "com.xiaodoudou.helldivers2-stratagems.setup";
// set at runtime too: Stream Deck only reloads manifest images when it restarts
const CLEAR_SVG: &str = include_str!("../../../tools/icon_src/clear.svg");
const STEAM_LAUNCH: &str = "steam://rungameid/553850"; // Helldivers 2's Steam app id

type Out = MessageOut<Value, Value, Value>;
type Loadout = Vec<Option<SlotView>>;

struct Key {
    action: String,
    slot: usize,
    show_name: bool,
    loadout: Vec<usize>, // a Stratagem Setup key's loadout stratagems (0: the first one chosen), in calling order
}

// A Stratagem Setup key calls SETUP_MIN to LOADOUT_SIZE of the player's loadout stratagems, picked by their place in the
// loadout rather than by menu slot (see Plugin::loadout_slot); a new one takes SETUP_DEFAULT (1-based: the first two).
// Between two of its stratagems it waits SETUP_GAP after the throw, so that the throw has ended when the menu opens again.
const SETUP_MIN: usize = 1;
const LOADOUT_SIZE: usize = 4;
const SETUP_DEFAULT: [usize; 2] = [1, 2];
const SETUP_GAP: Duration = Duration::from_millis(1000);
const SLOT_MAX: usize = 12; // the slots the settings panels offer

/// Where one of the player's loadout stratagems is in the menu, as far as it is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    At(usize), // this menu slot
    Waiting,   // not known yet: the menu has not been read up to it
    Missing,   // the loadout has fewer stratagems
}

/// What a key shows for one slot, as the picture cache knows it: stratagem, status, fill step, badge.
type IconKey = (usize, Status, u8, u64, Option<Left>);
/// The whole seconds a cooldown has left, and whether a timer read on screen says so (else the fill's estimate).
type Left = (u32, bool);

enum Event {
    Loadout(Loadout, Vec<Option<usize>>), // the menu slots, and the player's chosen loadout (see Engine::chosen)
    State(GameState),                     // whether the game can be read, and whether a mission is on
    Standby(bool),                        // the game is not running: nothing is scanned until it starts

    Done { context: String, result: Result<(), String> },
}

#[derive(Clone)]
struct Stratagem {
    name: String,
    code: String,
    png: Vec<u8>,  // the picture its key shows: an 8-bit RGBA PNG, ICON_SIZE square
    mission: bool, // given by the game (gold: Reinforce, a mission's own...), never one a player chooses
}

/// The matcher's catalog with the picture each stratagem's key shows: its icon as the game draws it, made from the
/// game's own texture: the very icon the matcher compares the screen with.
fn catalog(m: &Matcher) -> Vec<Stratagem> {
    m.catalog
        .iter()
        .enumerate()
        .map(|(i, s)| Stratagem { name: s.name.clone(), code: s.code.clone(), png: png_rgba(m.icon(i)), mission: s.given() })
        .collect()
}

/// An opaque 8-bit RGBA PNG of `img`.
fn png_rgba(img: &Img) -> Vec<u8> {
    let px: Vec<u8> =
        img.px.as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255.0].map(|v| v.round().clamp(0.0, 255.0) as u8)).collect();
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, img.w as u32, img.h as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().and_then(|mut w| w.write_image_data(&px)).expect("encoding into memory");
    out
}

static LOG: OnceLock<(Mutex<std::fs::File>, Instant)> = OnceLock::new();

fn log(msg: impl AsRef<str>) {
    if let Some((file, start)) = LOG.get() {
        let mut f = file.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(f, "[{:>9.3}] {}", start.elapsed().as_secs_f64(), msg.as_ref());
    }
}

const ISSUES: &str = "https://github.com/xiaodoudou/streamdeck-helldivers2-stratagems-plugin/issues/new";
/// Log lines a bug report shows in the issue itself; the log as a whole goes through the clipboard.
const REPORT_LINES: &[&str] = &["game state", "mission start", "calling", "cannot read", "refused", "skipped", "panic", "HUD scale found"];
/// The lines that tell the setup: the last of each is listed in the report.
const REPORT_SETUP: &[&str] = &["settings:", "game position", "game HUD settings", "game key bindings"];
const REPORT_URL: usize = 7000; // GitHub refuses a link much over 8000 characters, and the body travels in it
const REPORT_LOG: usize = 40_000; // an issue holds 65 536 characters
const REPORT_PREV_LOG: usize = 12_000;

/// The text with the Windows account's name taken out of its paths.
fn anonymised(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("Users\\") {
        let name = i + "Users".len() + rest[i + "Users".len()..].find(|c| c != '\\').unwrap_or(0);
        out.push_str(&rest[..name]);
        out.push_str("user");
        rest = &rest[name..];
        rest = &rest[rest.find(['\\', '/', '"', '\n']).unwrap_or(rest.len())..];
    }
    out + rest
}

/// The end of the text, from a line's start, in `max` bytes at most.
fn tail(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let from = (text.len() - max..text.len()).find(|&i| text.is_char_boundary(i)).unwrap_or(text.len());
    if text.as_bytes()[from - 1] == b'\n' {
        return &text[from..];
    }
    text[from..].find('\n').map_or("", |i| &text[from + i + 1..])
}

fn url_encoded(text: &str) -> String {
    text.bytes().fold(String::new(), |mut out, b| {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
        out
    })
}

/// A bug report from this run's log and the one before: the link that opens a new issue with the report filled in,
/// and the logs themselves, to paste into it (a link is too short for them, and cannot attach a file).
fn bug_report(version: &str, log: &str, prev: &str) -> (String, String) {
    let (log, prev) = (anonymised(log), anonymised(prev));
    let said = |line: &str| line.split_once("] ").map_or(line, |(_, said)| said).chars().take(600).collect::<String>();
    let setup: Vec<String> =
        REPORT_SETUP.iter().filter_map(|key| log.lines().rev().find(|l| l.contains(key))).map(|l| format!("- {}", said(l))).collect();
    let lines: Vec<&str> = log.lines().filter(|l| REPORT_LINES.iter().any(|key| l.contains(key))).collect();
    let body = |excerpt: usize| {
        let kept: Vec<String> = lines.iter().rev().take(excerpt).rev().map(|l| l.chars().take(200).collect()).collect();
        format!(
            "### What happened\n\n<!-- What you did, what you expected, and what the keys showed. -->\n\n\
             ### Setup\n\n- Plugin {version}\n{}\n\n### Log excerpt\n\n```text\n{}\n```\n\n\
             ### Full log\n\n<!-- The full log is in your clipboard: click on this line and press Ctrl+V. -->\n",
            setup.join("\n"),
            kept.join("\n")
        )
    };
    let link = |excerpt: usize| format!("{ISSUES}?labels=bug&body={}", url_encoded(&body(excerpt)));
    let url = (0..=lines.len().min(40)).rev().map(link).find(|url| url.len() <= REPORT_URL).unwrap_or_else(|| link(0));
    let fold = |name: &str, text: &str| format!("<details><summary>{name}</summary>\n\n```text\n{text}\n```\n\n</details>\n");
    let mut logs = fold("hd2-plugin.log", tail(log.trim_end(), REPORT_LOG));
    if !prev.trim().is_empty() {
        logs += &fold("hd2-plugin.prev.log (the run before)", tail(prev.trim_end(), REPORT_PREV_LOG));
    }
    (url, logs)
}

/// End any other copy still running (a previous launch Stream Deck lost track of, or one under the
/// plugin's earlier name hd-plugin.exe): the newest wins.
fn end_older_instances() {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{GetCurrentProcessId, OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    unsafe {
        let me = GetCurrentProcessId();
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return };
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snap, &mut e).is_ok();
        while more {
            let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            let name = String::from_utf16_lossy(&e.szExeFile[..len]);
            if e.th32ProcessID != me
                && (name.eq_ignore_ascii_case("hd2-plugin.exe") || name.eq_ignore_ascii_case("hd-plugin.exe"))
                && let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, e.th32ProcessID)
            {
                let _ = TerminateProcess(h, 0);
                let _ = CloseHandle(h);
                log(format!("ended older instance pid {}", e.th32ProcessID));
            }
            more = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
}

/// Log whether this process runs inside a Windows job and which UI restrictions that job imposes:
/// JOB_OBJECT_UILIMIT_HANDLES would hide other programs' windows (and the foreground window) from us.
fn log_job() {
    use windows::Win32::System::JobObjects::{
        IsProcessInJob, JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicUIRestrictions,
        JobObjectExtendedLimitInformation, QueryInformationJobObject,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;
    unsafe {
        let mut in_job = windows::core::BOOL(0);
        let _ = IsProcessInJob(GetCurrentProcess(), None, &mut in_job);
        if !in_job.as_bool() {
            log("not in a job");
            return;
        }
        let mut ui = JOBOBJECT_BASIC_UI_RESTRICTIONS::default();
        let ui_ok = QueryInformationJobObject(
            None,
            JobObjectBasicUIRestrictions,
            &mut ui as *mut _ as *mut _,
            size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32,
            None,
        );
        let mut ext = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        let ext_ok = QueryInformationJobObject(
            None,
            JobObjectExtendedLimitInformation,
            &mut ext as *mut _ as *mut _,
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            None,
        );
        log(format!(
            "in a job: ui restrictions {:#06x} ({}), limit flags {:#010x} ({})",
            ui.UIRestrictionsClass.0,
            if ui_ok.is_ok() { "read" } else { "unreadable" },
            ext.BasicLimitInformation.LimitFlags.0,
            if ext_ok.is_ok() { "read" } else { "unreadable" }
        ));
    }
}

/// Stream Deck launches plugins with `-port N -pluginUUID X -registerEvent Y -info {...}`.
/// Parsed by hand: a strict parse of -info could reject fields from a newer Stream Deck.
fn launch_args() -> Option<(u16, String, String)> {
    let a: Vec<String> = std::env::args().collect();
    let get = |k: &str| a.iter().position(|x| x == k).and_then(|i| a.get(i + 1)).cloned();
    Some((get("-port")?.parse().ok()?, get("-pluginUUID")?, get("-registerEvent")?))
}

fn data_url(mime: &str, bytes: &[u8]) -> String {
    format!("data:{mime};base64,{}", B64.encode(bytes))
}

// standby (game not running): keys turn to these greys and stop animating
const IDLE_FRAME: &str = "#5c5c5c";
const IDLE_INNER: &str = "#1c1c1c";
const IDLE_INK: &str = "#9a9a9a";

/// Signal-acquiring tile: the fan of arcs fills in over `step` 0..3; all grey and lit in standby.
fn acquiring(step: usize, idle: bool) -> String {
    let (frame, frame_opacity, inner, ink) =
        if idle { (IDLE_FRAME, 1.0, IDLE_INNER, IDLE_INK) } else { ("#c9b269", 0.45, "#26241a", "#ffffee") };
    let step = if idle { 3 } else { step };
    let arc = |r: f64| {
        let d = r * std::f64::consts::FRAC_1_SQRT_2;
        format!("M{:.1} {:.1} A{r} {r} 0 0 1 {:.1} {:.1}", 72.0 - d, 96.0 - d, 72.0 + d, 96.0 - d)
    };
    let arcs: String = [20.0, 36.0, 52.0]
        .iter()
        .enumerate()
        .map(|(i, &r)| {
            format!(
                r##"<path d="{}" fill="none" stroke="{ink}" stroke-width="7" stroke-linecap="round" opacity="{}"/>"##,
                arc(r),
                if i < step { 1.0 } else { 0.2 }
            )
        })
        .collect();
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144"><rect width="144" height="144" fill="{frame}" fill-opacity="{frame_opacity}"/><rect x="11" y="11" width="122" height="122" fill="{inner}"/>{arcs}<circle cx="72" cy="96" r="7" fill="{ink}"/></svg>"##
    );
    data_url("image/svg+xml", svg.as_bytes())
}

/// Clear key, greyed out in standby.
fn clear_icon(idle: bool) -> String {
    let svg = if idle {
        CLEAR_SVG.replace("#dc6455", IDLE_FRAME).replace("#190301", IDLE_INNER).replace("#ffffee", IDLE_INK)
    } else {
        CLEAR_SVG.to_string()
    };
    data_url("image/svg+xml", svg.as_bytes())
}

/// Scan key in standby: a start button that launches the game.
fn start_icon() -> String {
    let ink = "#ffd23f";
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144"><rect width="144" height="144" fill="{ink}"/><rect x="11" y="11" width="122" height="122" fill="#363426"/><g transform="translate(72 72)" fill="{ink}" stroke="{ink}" stroke-width="6" stroke-linejoin="round"><circle r="38" fill="none"/><path d="M-11 -19 L22 0 L-11 19 Z"/></g></svg>"##
    );
    data_url("image/svg+xml", svg.as_bytes())
}

/// Scan key: the radar from imgs/scan with its sweep turned by `angle` degrees.
fn radar(angle: u32, ink: &str) -> String {
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144"><rect width="144" height="144" fill="{ink}"/><rect x="11" y="11" width="122" height="122" fill="#363426"/><g transform="translate(72 72)" fill="none" stroke="{ink}" stroke-width="6" stroke-linecap="round"><circle r="38"/><circle r="20" stroke-opacity=".5"/><g transform="rotate({angle})"><path d="M0 0 L38 0 A38 38 0 0 0 26.9 -26.9 Z" fill="{ink}" fill-opacity=".22" stroke="none"/><path d="M0 0 L26.9 -26.9"/></g><circle cx="-17" cy="15" r="5.5" fill="{ink}" stroke="none"/></g></svg>"##
    );
    data_url("image/svg+xml", svg.as_bytes())
}

fn blank() -> String {
    data_url(
        "image/svg+xml",
        br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 144 144"><rect width="144" height="144" fill="#000"/></svg>"##,
    )
}

const FILL: [f32; 3] = [139.0, 128.0, 112.0]; // the game's beige progress fill
const CREAM: [f32; 3] = [240.0, 232.0, 214.0]; // glyph and edge line inside the fill

/// The stratagem icon (`png`, as stored) with the game's progress overlay across the whole icon,
/// frame included: a beige fill with a cream glyph, rising from the bottom while cooling down, coming
/// down from the top while inbound, covering it all when unavailable. With nothing to draw, the icon
/// itself, as it is. None when it needs drawing and cannot be decoded.
fn icon_png<'a>(png: &'a [u8], view: &SlotView, left: Option<Left>) -> Option<Cow<'a, [u8]>> {
    let covered = match view.status {
        Status::Unavailable => true,
        Status::Cooldown | Status::Active => view.fill > 0.0,
        Status::Ready | Status::Unknown => false,
    };
    if !covered && view.badge.is_none() && left.is_none() {
        return Some(Cow::Borrowed(png));
    }
    let decoder = png::Decoder::new(std::io::Cursor::new(png));
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return Some(Cow::Borrowed(png));
    }
    let (w, h) = (info.width as usize, info.height as usize);
    let px = &mut buf[..info.buffer_size()];
    let n = ((view.fill * h as f32).round() as usize).min(h);
    let (rows, line) = match view.status {
        _ if !covered => (0..0, None),
        Status::Cooldown => (h - n..h, Some(h - n)),
        Status::Active if n < h => (0..n, Some(n)),
        _ => (0..h, None),
    };
    for y in rows {
        for x in 0..w {
            let p = &mut px[(y * w + x) * 4..(y * w + x) * 4 + 3];
            let lum = 0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32;
            let c = if lum > 90.0 { CREAM } else { FILL };
            (p[0], p[1], p[2]) = (c[0] as u8, c[1] as u8, c[2] as u8);
        }
    }
    if let Some(ly) = line {
        for y in ly.saturating_sub(1)..(ly + 1).min(h) {
            for x in 0..w {
                let p = &mut px[(y * w + x) * 4..(y * w + x) * 4 + 3];
                (p[0], p[1], p[2]) = (CREAM[0] as u8, CREAM[1] as u8, CREAM[2] as u8);
            }
        }
    }
    if let Some(b) = &view.badge {
        draw_badge(px, w, h, b);
    }
    if let Some(left) = left {
        draw_left(px, w, h, left);
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, info.width, info.height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().ok()?.write_image_data(px).ok()?;
    }
    Some(Cow::Owned(out))
}

/// What a slot or setup key plays: after a press, the call-in typed or refused; and a cooldown over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flash {
    Launch,
    Denied,
    Ready,
}

const FLASH_FOR: Duration = Duration::from_millis(700);
const FLASH_TICK: Duration = Duration::from_millis(50);
const SUPER_YELLOW: [f32; 3] = [255.0, 233.0, 0.0];
const HAZARD_BLACK: [f32; 3] = [20.0, 18.0, 12.0];
const DENIED_RED: [f32; 3] = [220.0, 40.0, 30.0];
const READY_GLOW: [f32; 3] = [255.0, 255.0, 238.0];

/// The PNG data URL `url` with frame `t` (0 to 1) of `flash` over it: a launch glows yellow, then a ring spreads
/// from the middle out to the edges; a refusal pulses red twice inside a hazard-striped border; a cooldown over
/// glows pale while a ring closes in from the edges. None for an SVG.
fn flash_png(url: &str, flash: Flash, t: f32) -> Option<String> {
    let png = B64.decode(url.strip_prefix("data:image/png;base64,")?).ok()?;
    let mut reader = png::Decoder::new(std::io::Cursor::new(&png)).read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    let (w, h) = (info.width as usize, info.height as usize);
    let px = &mut buf[..info.buffer_size()];
    let half = w.min(h) as f32 / 2.0;
    let stripe = (w / 9).max(1);
    for y in 0..h {
        for x in 0..w {
            let p = &mut px[(y * w + x) * 4..(y * w + x) * 4 + 3];
            // square distance from the middle: 0 there, `half` at the edges
            let d = (x as f32 + 0.5 - w as f32 / 2.0).abs().max((y as f32 + 0.5 - h as f32 / 2.0).abs());
            let (c, a) = match flash {
                Flash::Launch => {
                    let glow = (1.0 - t / 0.35).max(0.0) * 0.55;
                    let ring = (1.0 - (d - t * half).abs() / (half * 0.14)).max(0.0) * (1.0 - t);
                    (SUPER_YELLOW, glow.max(ring))
                }
                Flash::Ready => {
                    let glow = (1.0 - t / 0.45).max(0.0) * 0.6;
                    let ring = (1.0 - (d - (1.0 - t) * half).abs() / (half * 0.14)).max(0.0) * (1.0 - t * 0.5);
                    if ring > glow { (SUPER_YELLOW, ring) } else { (READY_GLOW, glow) }
                }
                Flash::Denied => {
                    let pulse = ((t * 2.0).fract() * std::f32::consts::PI).sin();
                    if d > half * 0.84 {
                        (if ((x + y) / stripe).is_multiple_of(2) { SUPER_YELLOW } else { HAZARD_BLACK }, pulse)
                    } else {
                        (DENIED_RED, 0.5 * pulse)
                    }
                }
            };
            for i in 0..3 {
                p[i] = (p[i] as f32 * (1.0 - a) + c[i] * a).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, info.width, info.height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().ok()?.write_image_data(px).ok()?;
    Some(data_url("image/png", &out))
}

/// What one place of a Stratagem Setup key shows: what its slot's own key would show.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Cell {
    Icon(IconKey),        // the stratagem, as its slot key draws it
    Waiting(usize, bool), // the slot not read yet: the signal of `acquiring`, at this step, greyed in standby
    Empty,                // nothing in that slot this mission: black
}

/// "#rrggbb" as RGB values.
fn rgb(hex: &str) -> [f32; 3] {
    std::array::from_fn(|c| u8::from_str_radix(&hex[1 + 2 * c..3 + 2 * c], 16).map_or(0.0, f32::from))
}

/// The picture of `acquiring` drawn `size` pixels square (from its 144-unit design, sampling each pixel 3x3 times),
/// for a place of a Stratagem Setup key.
fn acquiring_img(step: usize, idle: bool, size: usize) -> Img {
    let (frame, frame_opacity, inner, ink) =
        if idle { (rgb(IDLE_FRAME), 1.0, rgb(IDLE_INNER), rgb(IDLE_INK)) } else { (rgb("#c9b269"), 0.45, rgb("#26241a"), rgb("#ffffee")) };
    let step = if idle { 3 } else { step };
    let mix = |under: [f32; 3], over: [f32; 3], a: f32| -> [f32; 3] { std::array::from_fn(|c| under[c] * (1.0 - a) + over[c] * a) };
    let at = |x: f64, y: f64| -> [f32; 3] {
        let mut p = if (11.0..133.0).contains(&x) && (11.0..133.0).contains(&y) { inner } else { mix([0.0; 3], frame, frame_opacity) };
        let (dx, dy) = (x - 72.0, y - 96.0);
        let dist = dx.hypot(dy);
        for (i, r) in [20.0, 36.0, 52.0].into_iter().enumerate() {
            // a quarter circle over the dot, from 45 degrees left of the top to 45 degrees right, with round ends
            let d = r * std::f64::consts::FRAC_1_SQRT_2;
            let on_arc = -dy >= dx.abs() && (dist - r).abs() <= 3.5;
            let on_end = [(-d, -d), (d, -d)].iter().any(|&(ex, ey)| (dx - ex).hypot(dy - ey) <= 3.5);
            if on_arc || on_end {
                p = mix(p, ink, if i < step { 1.0 } else { 0.2 });
            }
        }
        if dist <= 7.0 { ink } else { p }
    };
    let mut img = Img::new(size, size);
    let unit = 144.0 / size as f64;
    for y in 0..size {
        for x in 0..size {
            let mut sum = [0.0f32; 3];
            for (i, j) in (0..3).flat_map(|i| (0..3).map(move |j| (i, j))) {
                let p = at((x as f64 + (i as f64 + 0.5) / 3.0) * unit, (y as f64 + (j as f64 + 0.5) / 3.0) * unit);
                (0..3).for_each(|c| sum[c] += p[c] / 9.0);
            }
            img.px[(y * size + x) * 3..(y * size + x) * 3 + 3].copy_from_slice(&sum);
        }
    }
    img
}

/// A Stratagem Setup key's picture: its slots as their own keys show them. One fills the key, as on its slot key;
/// two sit side by side, and three or four in a square of four places (the third centred under the first two).
/// `cells` pairs each place with its stratagem's picture as its slot key draws it, when it shows one.
fn setup_png(cells: &[(Cell, Option<Vec<u8>>)]) -> Vec<u8> {
    const CELL: usize = 68;
    let (side, places): (usize, &[(usize, usize)]) = match cells.len() {
        1 => (ICON_SIZE, &[(0, 0)]),
        0 | 2 => (CELL, &[(2, 38), (74, 38)]),
        3 => (CELL, &[(2, 2), (74, 2), (38, 74)]),
        _ => (CELL, &[(2, 2), (74, 2), (2, 74), (74, 74)]),
    };
    let mut key = Img::new(ICON_SIZE, ICON_SIZE);
    for (&(x, y), (cell, png)) in places.iter().zip(cells) {
        let cell = match cell {
            Cell::Icon(_) => png
                .as_deref()
                .and_then(|b| Img::decode_png(b).ok())
                .map(|i| i.resize_area(side, side))
                .unwrap_or_else(|| Img::new(side, side)),
            &Cell::Waiting(step, idle) => acquiring_img(step, idle, side),
            Cell::Empty => Img::new(side, side),
        };
        for row in 0..side {
            let to = ((y + row) * ICON_SIZE + x) * 3;
            key.px[to..to + side * 3].copy_from_slice(&cell.px[row * side * 3..(row + 1) * side * 3]);
        }
    }
    png_rgba(&key)
}

/// Whether a press on a slot showing `v` is let through: not while cooling down (unless close enough to its end,
/// see near_ready), unavailable, or already on its way. A slot only read from the loadout screen always is: when the
/// mission HUD can't be read, the game is the only judge left.
fn callable(v: &SlotView, now: Instant) -> bool {
    v.prefilled || !matches!(v.status, Status::Cooldown | Status::Unavailable | Status::Active) || near_ready(v, now)
}

/// A Setup key of several stratagems throws each to call the next; a single one throws as slot keys do (auto_throw).
fn setup_throws(picked: usize, auto_throw: bool) -> bool {
    picked > 1 || auto_throw
}

const BADGE_BG: [f32; 3] = [232.0, 229.0, 206.0];
const BADGE_INK: [f32; 3] = [61.0, 60.0, 39.0];

const BADGE_PAD: (f32, f32) = (7.0, 5.0); // cream margin around the digits in the game, at 1440p

/// Redraw the game's count badge in the icon's bottom-right corner, at the in-game size relative to the icon (57 px
/// icon at 1440p). A number read from it is drawn with the glyphs at the key's size, cleanly; otherwise the captured
/// digits are blown up, smoothed by sampling each key pixel 3x3 times.
fn draw_badge(px: &mut [u8], w: usize, h: usize, b: &hd_scanner::engine::Badge) {
    let s = w as f32 / 57.0;
    let (sw, sh) = (b.w as f32 + 2.0 * BADGE_PAD.0, b.h as f32 + 2.0 * BADGE_PAD.1); // badge size in game pixels
    let (bw, bh) = (((sw * s).round() as usize).min(w), ((sh * s).round() as usize).min(h));
    let (ox, oy) = (w - bw, h - bh);
    // the digits' place inside the badge, in key pixels
    let (dx, dy) = ((BADGE_PAD.0 * s).round() as usize, (BADGE_PAD.1 * s).round() as usize);
    let (dw, dh) = (bw.saturating_sub(2 * dx), bh.saturating_sub(2 * dy));
    let clean = b.number.as_deref().map(|n| hd_scanner::glyphs::render(n, dw, dh));
    for ty in 0..bh {
        for tx in 0..bw {
            let t = match &clean {
                Some(ink) => {
                    let inside = (dx..dx + dw).contains(&tx) && (dy..dy + dh).contains(&ty);
                    if inside { ink[(ty - dy) * dw + tx - dx] } else { 0.0 }
                }
                None => {
                    let mut ink = 0.0f32;
                    for i in 0..3 {
                        for j in 0..3 {
                            let gx = (tx as f32 + (i as f32 + 0.5) / 3.0) / s - BADGE_PAD.0;
                            let gy = (ty as f32 + (j as f32 + 0.5) / 3.0) / s - BADGE_PAD.1;
                            if gx >= 0.0 && gy >= 0.0 && (gx as usize) < b.w && (gy as usize) < b.h {
                                ink += b.bits[gy as usize * b.w + gx as usize] as u8 as f32;
                            }
                        }
                    }
                    ink / 9.0
                }
            };
            let p = &mut px[((oy + ty) * w + ox + tx) * 4..((oy + ty) * w + ox + tx) * 4 + 4];
            for c in 0..3 {
                p[c] = (BADGE_BG[c] * (1.0 - t) + BADGE_INK[c] * t) as u8;
            }
            p[3] = 255;
        }
    }
}

const LEFT_HEIGHT: f32 = 0.42; // the seconds left's digits, as a share of the icon's height
const LEFT_OUTLINE: f32 = 0.035; // the dark outline around them, as a share of the icon's height
const OUTLINE: [f32; 3] = [20.0, 19.0, 14.0];

/// The seconds a cooldown has left, large in the middle of the icon in the badge's digits, cream with a dark outline.
/// The ink of `n` centred in a `w` x `h` box, put together from single digits: glyphs::render keeps each digit it
/// drew, so a countdown costs ten slow drawings in all, not one a second (0.1 s each, on the thread that takes presses).
fn number_ink(n: u32, w: usize, h: usize) -> Vec<f32> {
    use hd_scanner::glyphs::{BOX, render};
    let digits = n.to_string();
    let cell = (h as f32 * BOX.0 / BOX.1).round() as usize;
    let gap = (h as f32 * 1.6 / BOX.1).round() as usize;
    let total = digits.len() * cell + (digits.len() - 1) * gap;
    let x0 = (w as isize - total as isize) / 2;
    let mut out = vec![0.0f32; w * h];
    for (k, d) in digits.chars().enumerate() {
        let ink = render(&d.to_string(), cell, h);
        let at = x0 + (k * (cell + gap)) as isize;
        for y in 0..h {
            for x in 0..cell {
                let to = at + x as isize;
                if (0..w as isize).contains(&to) {
                    out[y * w + to as usize] = ink[y * cell + x];
                }
            }
        }
    }
    out
}

/// Draws every digit once, off the main thread, so the first countdown doesn't wait for them.
fn warm_digits() {
    let dh = (ICON_SIZE as f32 * LEFT_HEIGHT).round() as usize;
    let r = ((ICON_SIZE as f32 * LEFT_OUTLINE).round() as usize).max(1);
    for n in 0..10 {
        number_ink(n, ICON_SIZE.saturating_sub(4 * r), dh);
    }
}

fn draw_left(px: &mut [u8], w: usize, h: usize, (secs, _): Left) {
    let r = ((h as f32 * LEFT_OUTLINE).round() as usize).max(1);
    let dh = (h as f32 * LEFT_HEIGHT).round() as usize;
    let dw = w.saturating_sub(4 * r);
    let (dx, dy) = ((w - dw) / 2, (h - dh) / 2);
    let ink = number_ink(secs, dw, dh);
    let at = |x: isize, y: isize| -> f32 {
        let (x, y) = (x - dx as isize, y - dy as isize);
        if x < 0 || y < 0 || x >= dw as isize || y >= dh as isize { 0.0 } else { ink[y as usize * dw + x as usize] }
    };
    let ri = r as isize;
    for y in dy.saturating_sub(r)..(dy + dh + r).min(h) {
        for x in dx.saturating_sub(r)..(dx + dw + r).min(w) {
            let (xi, yi) = (x as isize, y as isize);
            let t = at(xi, yi);
            // the outline: the most ink within r pixels
            let mut o = t;
            for j in -ri..=ri {
                for i in -ri..=ri {
                    if i * i + j * j <= ri * ri {
                        o = o.max(at(xi + i, yi + j));
                    }
                }
            }
            if o == 0.0 {
                continue;
            }
            let p = &mut px[(y * w + x) * 4..(y * w + x) * 4 + 4];
            for c in 0..3 {
                let under = p[c] as f32 * (1.0 - o) + OUTLINE[c] * o;
                p[c] = (under * (1.0 - t) + CREAM[c] * t) as u8;
            }
            p[3] = 255;
        }
    }
}

/// The game size the plugin found, and how, for the Scan key's panel.
fn found_size((w, h): (usize, usize), source: Source) -> String {
    let how = match source {
        Source::Window | Source::Foreground => "from its window",
        Source::LastKnown => "where its window was last seen",
        Source::MainScreen => "the main screen's size: the window itself can't be seen",
    };
    format!("{w}x{h} ({how})")
}

fn set_image(context: &str, image: String) -> Out {
    MessageOut::SetImage { context: context.into(), payload: ImagePayload { image: Some(image), target: Target::Both, state: None } }
}

fn set_title(context: &str, title: &str) -> Out {
    MessageOut::SetTitle { context: context.into(), payload: TitlePayload { title: Some(title.into()), target: Target::Both, state: None } }
}

/// Whether a press on a cooling slot goes through at `now`: close enough to its end.
fn near_ready(v: &SlotView, now: Instant) -> bool {
    v.status == Status::Cooldown
        && v.ready.is_some_and(|r| r.at.saturating_duration_since(now) <= if r.timed { TIMER_SLACK } else { NEAR_READY })
}

fn describe(l: &Loadout, names: &[String]) -> String {
    let now = Instant::now();
    // seconds to ready, "t" when from the status line's timer
    let left = |r: &Option<engine::ReadyAt>| match r {
        Some(r) => format!(" {:.0}s{}", r.at.saturating_duration_since(now).as_secs_f32(), if r.timed { "t" } else { "" }),
        None => String::new(),
    };
    l.iter()
        .enumerate()
        .map(|(k, v)| match v {
            None => format!("{}: ?", k + 1),
            Some(v) => format!("{}: {} {:?} {:.0}%{}", k + 1, names[v.index], v.status, v.fill * 100.0, left(&v.ready)),
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

struct Plugin {
    keys: HashMap<String, Key>,
    loadout: Loadout,
    chosen: Vec<Option<usize>>, // the player's loadout as read from the card, in the order chosen (see Engine::chosen)
    catalog: Vec<Stratagem>,
    icons: HashMap<IconKey, String>,
    setups: HashMap<Vec<Cell>, String>, // Stratagem Setup pictures, by what their places show
    frame: usize,                       // animation tick, every ANIM
    state: GameState,
    standby: bool,                              // the game is not running
    seconds: bool,                              // cooling keys show the seconds left (Config::cooldown_seconds)
    flashes: HashMap<String, (Flash, Instant)>, // keys playing a launch or a refusal, since when (see flash_png)
    cooling: Vec<String>,                       // slot keys that showed a cooldown at the last tick
}

const ANIM: Duration = Duration::from_millis(200);
const BURST: Duration = Duration::from_secs(4); // after a call-in, scan fast to catch the game's state change
const BURST_PERIOD: Duration = Duration::from_millis(50);
const MENU_SETTLE: Duration = Duration::from_secs(2); // after the HUD appears, before opening the menu
// A cooldown this close to its estimated end lets a press through anyway: the last sliver of the fill is
// too thin to measure (if it is not quite ready, the game ignores the code). With a timer read on screen
// the end is known, and only TIMER_SLACK of it is given away.
const NEAR_READY: Duration = Duration::from_millis(1500);
const TIMER_SLACK: Duration = Duration::from_millis(300);
// A timed key counts down to 1, then shows ready and lets presses through for the timer's last second.
const READY_EARLY: Duration = Duration::from_secs(1);
// at mission start, the menu is tried every MENU_RETRY until it opens, MENU_TRIES times at most (about 20 s)
const MENU_RETRY: Duration = Duration::from_secs(2);
const MENU_TRIES: u32 = 10;
// A mission expected from the loadout screen (Engine::mission_expected) is tried at once and more often: the HUD
// showing Reinforce is the cue, and a press the game ignores during the landing costs nothing.
const MENU_SETTLE_EXPECTED: Duration = Duration::from_millis(300);
const MENU_RETRY_EXPECTED: Duration = Duration::from_secs(1);
const MENU_TRIES_EXPECTED: u32 = 20;
const MENU_OPEN_ROWS: usize = 4; // the open menu lists Reinforce, SoS Beacon and Resupply, plus the loadout
const GAME_POLL: Duration = Duration::from_secs(2); // how often to check that the game is running
const CARD_PERIOD: Duration = Duration::from_secs(1); // how often to look for the loadout screen before a mission

/// Lets a key press wake the scan thread and switch it to fast scans for a while.
#[derive(Default)]
struct Wake {
    until: Mutex<Option<Instant>>,
    cv: std::sync::Condvar,
    recheck: std::sync::atomic::AtomicBool, // look for the game process now, not at the next GAME_POLL
}

impl Wake {
    fn recheck(&self) {
        self.recheck.store(true, std::sync::atomic::Ordering::Relaxed);
        self.cv.notify_one();
    }

    fn take_recheck(&self) -> bool {
        self.recheck.swap(false, std::sync::atomic::Ordering::Relaxed)
    }

    fn burst(&self) {
        *self.until.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now() + BURST);
        self.cv.notify_one();
    }

    /// Sleep for `normal`, or BURST_PERIOD while a burst lasts; returns early when woken.
    fn sleep(&self, normal: Duration, spent: Duration) {
        let guard = self.until.lock().unwrap_or_else(|e| e.into_inner());
        let period = if guard.is_some_and(|u| Instant::now() < u) { BURST_PERIOD } else { normal };
        let wait = period.saturating_sub(spent).max(Duration::from_millis(10));
        let _ = self.cv.wait_timeout(guard, wait);
    }
}

impl Plugin {
    /// An unread slot inside the menu is still acquiring, and so is every slot until the open menu has
    /// been read once (it always lists Reinforce, SoS Beacon and Resupply before the loadout);
    /// past the last slot of a read menu it is blank.
    fn is_acquiring(&self, slot: usize) -> bool {
        self.view(slot).is_none() && (self.loadout.len() < 4 || slot < self.loadout.len())
    }

    fn paint(&mut self, context: &str) -> Vec<Out> {
        let Some(key) = self.keys.get(context) else { return vec![] };
        if key.action == CLEAR {
            return vec![set_image(context, clear_icon(self.standby))];
        }
        if key.action == SCAN {
            if self.standby {
                return vec![set_image(context, start_icon())];
            }
            // the sweep turns while the game is being read, and rests when it cannot be seen
            let angle = if self.state != GameState::Missing { (self.frame as u32 * 30) % 360 } else { 0 };
            let ink = match self.state {
                GameState::Mission => "#7be07b",
                GameState::Lobby => "#ffd23f",
                GameState::Missing => "#8a8a8a",
            };
            return vec![set_image(context, radar(angle, ink))];
        }
        if key.action == SETUP {
            let places: Vec<Place> = key.loadout.iter().map(|&k| self.loadout_slot(k)).collect();
            let views: Vec<Option<SlotView>> = places.iter().map(|p| if let Place::At(s) = *p { self.view(s) } else { None }).collect();
            let id: Vec<Cell> = places
                .iter()
                .zip(&views)
                .map(|(p, v)| match (p, v) {
                    (_, Some(v)) => Cell::Icon(self.icon_key(v)),
                    (Place::Missing, None) => Cell::Empty,
                    _ => Cell::Waiting(if self.standby { 3 } else { self.frame / 3 % 4 }, self.standby),
                })
                .collect();
            if let Some(image) = self.setups.get(&id) {
                return vec![set_image(context, self.flashed(context, image.clone()))];
            }
            let cells: Vec<(Cell, Option<Vec<u8>>)> = id
                .iter()
                .zip(&views)
                .map(|(cell, v)| {
                    let left = if let Cell::Icon(k) = cell { k.4 } else { None };
                    (cell.clone(), v.as_ref().and_then(|v| icon_png(&self.catalog[v.index].png, v, left).map(Cow::into_owned)))
                })
                .collect();
            let image = data_url("image/png", &setup_png(&cells));
            // a picture counting down changes every second: not worth keeping
            if !id.iter().any(|c| matches!(c, Cell::Icon(k) if k.4.is_some())) {
                self.setups.insert(id, image.clone());
            }
            return vec![set_image(context, self.flashed(context, image))];
        }
        if key.action != SLOT {
            return vec![];
        }
        let (slot, show_name) = (key.slot, key.show_name);
        match self.view(slot) {
            Some(v) => {
                let id = self.icon_key(&v);
                let png = &self.catalog[v.index].png;
                let draw = || icon_png(png, &v, id.4).map(|b| data_url("image/png", &b)).unwrap_or_else(blank);
                // a picture counting down changes every second: not worth keeping
                let icon = if id.4.is_some() { draw() } else { self.icons.entry(id).or_insert_with(draw).clone() };
                let title = if show_name { self.catalog[v.index].name.as_str() } else { "" };
                vec![set_image(context, self.flashed(context, icon)), set_title(context, title)]
            }
            None => {
                let image = if self.is_acquiring(slot) { acquiring(self.frame / 3 % 4, self.standby) } else { blank() };
                vec![set_image(context, image), set_title(context, "")]
            }
        }
    }

    /// Plays `flash` on a slot or setup key showing an icon; any other key gets Stream Deck's own check or alert.
    fn flash(&mut self, context: &str, flash: Flash) -> Vec<Out> {
        if self.keys.get(context).is_some_and(|k| k.action == SLOT || k.action == SETUP) {
            self.flashes.insert(context.into(), (flash, Instant::now()));
            let out = self.paint(context);
            if out.iter().any(|m| matches!(m, MessageOut::SetImage { payload, .. } if payload.image.as_deref().is_some_and(|i| i.starts_with("data:image/png")))) {
                return out;
            }
            self.flashes.remove(context);
        }
        let context = context.to_string();
        match flash {
            Flash::Launch => vec![MessageOut::ShowOk { context }],
            Flash::Denied => vec![MessageOut::ShowAlert { context }],
            Flash::Ready => vec![],
        }
    }

    /// The slot keys whose cooldown ended since the last call: their keys show ready now, having shown a cooldown.
    fn cooled(&mut self) -> Vec<String> {
        let shows = |p: &Plugin, k: &Key, st: Status| k.action == SLOT && p.view(k.slot).is_some_and(|v| v.status == st);
        let cooling: Vec<String> = self.keys.iter().filter(|(_, k)| shows(self, k, Status::Cooldown)).map(|(c, _)| c.clone()).collect();
        let was = std::mem::replace(&mut self.cooling, cooling);
        was.into_iter().filter(|c| self.keys.get(c).is_some_and(|k| shows(self, k, Status::Ready))).collect()
    }

    /// `image` with the frame of the flash `context` is playing, if any.
    fn flashed(&self, context: &str, image: String) -> String {
        match self.flashes.get(context) {
            Some(&(f, at)) if at.elapsed() < FLASH_FOR => {
                flash_png(&image, f, at.elapsed().as_secs_f32() / FLASH_FOR.as_secs_f32()).unwrap_or(image)
            }
            _ => image,
        }
    }

    /// Where the player's loadout stratagem `k` (0: the first one chosen) is in the menu. The loadout stratagems sit
    /// together, in the order chosen, after any a mission gives, so once one of them is found by what it is (the card
    /// says which stratagem that is), the others are placed from it. This holds even when a mission puts a stratagem
    /// among them that the reader can't place, or one a player could have chosen, which counting the menu would stumble
    /// on. Without a card (the plugin started inside a mission), or with one the menu read in full doesn't match (an
    /// older loadout), it falls back to counting the stratagems a player chooses, in menu order, skipping the ones every
    /// mission gives. Waiting while the loadout has not been read yet.
    fn loadout_slot(&self, k: usize) -> Place {
        if let Some((n0, anchor)) = self.chosen.iter().enumerate().find_map(|(n, &c)| Some((n, c?))) {
            let read = self.loadout.len() >= MENU_OPEN_ROWS && self.loadout.iter().all(Option::is_some);
            let row = |s: usize| self.loadout.get(s).and_then(Option::as_ref);
            let players = |v: &SlotView| !self.catalog[v.index].mission;
            let known = self.chosen.iter().rposition(Option::is_some).map_or(0, |n| n + 1);
            // a place the card doesn't tell can hold any of the player's stratagems
            let fits = |s0: usize| {
                let mut places = self.chosen[..known].iter().enumerate();
                places.all(|(n, c)| row(s0 + n).is_some_and(|v| c.map_or_else(|| players(v), |index| v.index == index)))
            };
            let found = (0..self.loadout.len()).find(|&s| row(s).is_some_and(|v| v.index == anchor));
            match found.map(|s| s.checked_sub(n0)) {
                // with rows still unread, the first one found is enough; read in full, the menu must hold the whole card
                Some(Some(s0)) if !read || fits(s0) => {
                    let told = self.chosen.get(k).is_some_and(Option::is_some);
                    // past what the card tells: the fourth not read, or a loadout of fewer
                    let there = self.loadout.get(s0 + k).is_some_and(|v| v.as_ref().is_none_or(players));
                    return if told || there { Place::At(s0 + k) } else { Place::Missing };
                }
                None if !read => return Place::Waiting, // not on screen yet, so none is placed
                _ => {}
            }
        }
        let mut n = 0;
        for (s, v) in self.loadout.iter().enumerate() {
            match v {
                None => return Place::Waiting,
                Some(v) if self.catalog[v.index].mission => {}
                Some(_) if n == k => return Place::At(s),
                Some(_) => n += 1,
            }
        }
        // the open menu lists every slot; before it has been read (the closed HUD shows Reinforce only), nothing is known
        if self.loadout.len() < MENU_OPEN_ROWS { Place::Waiting } else { Place::Missing }
    }

    /// What slot `s` shows: nothing (searching) off the mission HUD, as on the ship, and unavailable while on its way.
    /// Only the keys change: the slot keeps what it holds until the mission is forgotten (see Engine::update).
    fn view(&self, s: usize) -> Option<SlotView> {
        let v = self.loadout.get(s).cloned().flatten()?;
        if self.state == GameState::Lobby && !v.prefilled {
            return None;
        }
        if v.status == Status::Active {
            return Some(SlotView { status: Status::Unavailable, fill: 1.0, ready: None, ..v });
        }
        if v.status == Status::Cooldown && v.ready.is_some_and(|r| r.timed && r.at.saturating_duration_since(Instant::now()) <= READY_EARLY)
        {
            return Some(SlotView { status: Status::Ready, fill: 0.0, ready: None, ..v });
        }
        Some(v)
    }

    /// What a cooling slot shows counting down, when the keys count down: None when not cooling or nearly done.
    fn left(&self, v: &SlotView, now: Instant) -> Option<Left> {
        let r = v.ready.filter(|_| self.seconds && v.status == Status::Cooldown)?;
        // the game's "T-00:09" holds 9 until 9 s are left, and the end is its timer's 0 (see engine TIMER_ROUNDING)
        let secs = r.at.saturating_duration_since(now).as_secs() as u32;
        (secs > 0).then_some((secs, r.timed))
    }

    /// Whether a key shows a countdown, to repaint it every second.
    fn counts_down(&self, k: &Key) -> bool {
        // the raw slot, not its view: a key turned ready early (READY_EARLY) still needs that one repaint
        let shows = |s: usize| {
            self.view(s).is_some()
                && self.loadout.get(s).cloned().flatten().is_some_and(|v| v.status == Status::Cooldown && v.ready.is_some())
        };
        match k.action.as_str() {
            SLOT => shows(k.slot),
            SETUP => k.loadout.iter().any(|&n| matches!(self.loadout_slot(n), Place::At(s) if shows(s))),
            _ => false,
        }
    }

    fn icon_key(&self, v: &SlotView) -> IconKey {
        (v.index, v.status, (v.fill * 72.0).round() as u8, v.badge.as_ref().map_or(0, |b| b.hash), self.left(v, Instant::now()))
    }

    fn paint_where(&mut self, keep: impl Fn(&Key) -> bool) -> Vec<Out> {
        let contexts: Vec<String> = self.keys.iter().filter(|(_, k)| keep(k)).map(|(c, _)| c.clone()).collect();
        contexts.iter().flat_map(|c| self.paint(c)).collect()
    }

    fn paint_slots(&mut self) -> Vec<Out> {
        self.paint_where(|k| k.action == SLOT || k.action == SETUP)
    }

    /// Settings of a key; a new slot key takes the first free slot and saves it.
    fn register(&mut self, action: &str, context: &str, settings: &Value) -> Vec<Out> {
        let mut out = Vec::new();
        let given = settings.get("slot").and_then(Value::as_u64).filter(|&n| n > 0).map(|n| n as usize - 1);
        let slot = match given {
            Some(s) => s,
            None if action == SLOT => {
                let used: Vec<usize> =
                    self.keys.iter().filter(|(c, k)| c.as_str() != context && k.action == SLOT).map(|(_, k)| k.slot).collect();
                let s = (0..).find(|s| !used.contains(s)).unwrap_or(0);
                let mut saved = settings.as_object().cloned().unwrap_or_default();
                saved.insert("slot".into(), json!(s + 1));
                out.push(MessageOut::SetSettings { context: context.into(), payload: Value::Object(saved) });
                s
            }
            None => 0,
        };
        let show_name = settings.get("show_name").and_then(Value::as_bool).unwrap_or(false);
        let mut loadout = Vec::new();
        if action == SETUP {
            // 1-based in the settings, each once, SETUP_MIN to LOADOUT_SIZE of them; anything else gets the default
            let given = settings.get("loadout").and_then(Value::as_array).cloned().unwrap_or_default();
            for n in given.iter().filter_map(Value::as_u64).map(|n| n as usize).filter(|n| (1..=LOADOUT_SIZE).contains(n)) {
                if !loadout.contains(&(n - 1)) {
                    loadout.push(n - 1);
                }
            }
            if loadout.len() < SETUP_MIN {
                loadout = SETUP_DEFAULT.iter().map(|n| n - 1).collect();
                let mut saved = settings.as_object().cloned().unwrap_or_default();
                saved.remove("slots"); // menu slots, as a build before 0.5.2 saved them
                saved.insert("loadout".into(), json!(SETUP_DEFAULT));
                out.push(MessageOut::SetSettings { context: context.into(), payload: Value::Object(saved) });
            }
        }
        self.keys.insert(context.into(), Key { action: action.into(), slot, show_name, loadout });
        out.extend(self.paint(context));
        out
    }
}

/// A panel refresh must never wait for the capture thread while it owns the engine.
fn scan_panel_snapshot(engine: &Mutex<Engine>, config: &Config, standby: bool) -> Option<(Option<String>, Value)> {
    let mut engine = match engine.try_lock() {
        Ok(engine) => engine,
        Err(std::sync::TryLockError::Poisoned(err)) => err.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    let detected = if standby { None } else { engine.measured.zip(engine.source).map(|(size, source)| found_size(size, source)) };
    let (file, scale, curve, size) = engine.hud_in_use(config);
    let keys = engine.game_keys();
    drop(engine);
    let size = size.map(|(w, h)| format!("{w}x{h}"));
    let keys = keys.map(|k| {
        json!({ "menu_key": k.menu_key, "menu_mode": k.menu_mode, "up": k.up, "down": k.down, "left": k.left, "right": k.right, "throw_key": k.throw_key })
    });
    let hud = json!({ "file": file, "scale": scale, "curve": curve, "size": size, "keys": keys });
    Some((detected, hud))
}

/// Scans on its own thread. Sends the loadout whenever what a key would show changes (including
/// cooldown progress drained by the clock while the menu is closed). Survives a scan that panics.
/// `by_hand` are the settings as saved; `cfg` the ones in effect, with the game's key bindings where they are followed.
fn scan_thread(
    engine: Arc<Mutex<Engine>>,
    cfg: Arc<Mutex<Config>>,
    by_hand: Arc<Mutex<Config>>,
    tx: mpsc::UnboundedSender<Event>,
    names: Vec<String>,
    wake: Arc<Wake>,
) {
    let (mut keys_read, mut last_keys): (Option<Instant>, Option<Option<hd_scanner::game_settings::GameKeys>>) = (None, None);
    let mut last: Loadout = Vec::new();
    let (mut last_err, mut was_state): (Option<String>, Option<GameState>) = (None, None);
    let mut last_source: (_, _, _, Option<String>) = (None, None, None, None);
    let mut last_scale = None;
    let mut last_hud = None;
    let (mut mission_since, mut menu_tries, mut menu_tried): (Option<Instant>, u32, Option<Instant>) = (None, 0, None);
    let mut left_mission: Option<Instant> = None; // when the HUD last went away (see new_mission)
    let mut expected = false; // the mission under way was expected from the loadout screen
    let mut menu_skip: Option<String> = None; // why the last mission-start menu read was refused, logged once
    let (mut beat, mut scans, mut focused) = (Instant::now(), 0u32, 0u32);
    let (mut running, mut looked): (Option<bool>, Option<Instant>) = (None, None);
    let mut card_read: Option<Instant> = None;
    loop {
        // the key bindings can change while the game is closed too (another PC, through Steam's cloud)
        if keys_read.is_none_or(|t| t.elapsed() >= GAME_POLL) {
            keys_read = Some(Instant::now());
            let mut e = engine.lock().unwrap_or_else(|p| p.into_inner());
            e.poll_game_settings();
            let keys = e.game_keys();
            drop(e);
            if last_keys.as_ref() != Some(&keys) {
                match &keys {
                    Some(k) => log(format!("game key bindings: {k:?}")),
                    None => log("game key bindings: not found"),
                }
                let saved = by_hand.lock().unwrap_or_else(|e| e.into_inner()).clone();
                *cfg.lock().unwrap_or_else(|e| e.into_inner()) = saved.with_game_keys(keys.as_ref());
                last_keys = Some(keys);
            }
        }
        let c = cfg.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let t = Instant::now();
        // standby while the game is not running: no capture at all, only a process check now and then
        if wake.take_recheck() || looked.is_none_or(|l| l.elapsed() >= GAME_POLL) {
            looked = Some(t);
            let up = hd_scanner::capture::running(&c.process_name);
            if running != Some(up) {
                log(if up { "game running: scanning" } else { "game not running: standby" });
                if !up && running.is_some() {
                    // the loadout belonged to the game that just closed
                    let mut e = engine.lock().unwrap_or_else(|p| p.into_inner());
                    e.forget();
                    last = e.loadout();
                    let chosen = e.chosen();
                    drop(e);
                    if tx.send(Event::Loadout(last.clone(), chosen)).is_err() {
                        return;
                    }
                }
                running = Some(up);
                if tx.send(Event::Standby(!up)).is_err() {
                    return;
                }
            }
        }
        if running == Some(false) {
            wake.sleep(GAME_POLL, t.elapsed());
            continue;
        }
        let (l, chosen, ms, err, state, mission, coming, rows_read) = {
            let mut e = engine.lock().unwrap_or_else(|p| p.into_inner());
            if c.auto_scan {
                if std::panic::catch_unwind(AssertUnwindSafe(|| e.scan(&c))).is_err() {
                    log("scan panicked; carrying on");
                }
                scans += 1;
                focused += e.focused as u32;
            }
            // before a mission, the player's card on the loadout screen tells the loadout: look for it now and then
            if c.auto_scan && e.game_state() == GameState::Lobby && card_read.is_none_or(|t: Instant| t.elapsed() >= CARD_PERIOD) {
                card_read = Some(Instant::now());
                match std::panic::catch_unwind(AssertUnwindSafe(|| e.read_card(&c))) {
                    Ok(Ok(true)) => log("read the loadout from the loadout screen"),
                    Ok(_) => {}
                    Err(_) => log("loadout screen read panicked; carrying on"),
                }
            }
            if (e.source, e.measured, e.read_from, &e.hidden_by) != (last_source.0, last_source.1, last_source.2, &last_source.3) {
                let size = e.measured.map_or(String::new(), |(w, h)| format!(", {w}x{h}"));
                let set = c.game_size().map_or(String::new(), |(w, h)| format!(" (Game resolution set to {w}x{h})"));
                let from = e.read_from.map_or(String::new(), |f| format!(", read from {f}"));
                let hidden = e.hidden_by.as_ref().map_or(String::new(), |h| format!("; on screen, {h}"));
                log(format!("game position from {:?}{size}{set}{from}{hidden}", e.source));
                last_source = (e.source, e.measured, e.read_from, e.hidden_by.clone());
            }
            if e.game_hud() != last_hud {
                if let Some(h) = e.game_hud() {
                    let curve = if h.curve > 0.0 { "; flattening the curved HUD before reading it" } else { "" };
                    log(format!("game HUD settings: scale {:.2}, curve {:.1}{curve}", h.scale, h.curve));
                }
                last_hud = e.game_hud();
            }
            if e.hud_scale != last_scale {
                if let Some(s) = e.hud_scale {
                    let used = if c.read_game_settings { "reading at it" } else { "the HUD scale is set by hand, so that one is used" };
                    log(format!("HUD scale found on screen: {s:.2}; {used}"));
                }
                last_scale = e.hud_scale;
            }
            (e.loadout(), e.chosen(), e.scan_ms, e.last_error.clone(), e.game_state(), e.mission_slots(), e.mission_expected(), e.last_rows)
        };
        if err != last_err {
            match &err {
                Some(msg) => log(format!("cannot read the game: {msg}")),
                None => log("reading the game"),
            }
            last_err = err;
        }
        if was_state != Some(state) {
            if state == GameState::Mission && new_mission(left_mission) {
                (mission_since, menu_tries, menu_tried, menu_skip, expected) = (Some(Instant::now()), 0, None, None, coming);
            } else if was_state == Some(GameState::Mission) {
                left_mission = Some(Instant::now());
            }
            log(format!(
                "game state {state:?}{}",
                if state == GameState::Mission && expected { " (expected from the loadout screen)" } else { "" }
            ));
            was_state = Some(state);
            if tx.send(Event::State(state)).is_err() {
                return;
            }
        }
        let (settle, retry, tries) =
            if expected { (MENU_SETTLE_EXPECTED, MENU_RETRY_EXPECTED, MENU_TRIES_EXPECTED) } else { (MENU_SETTLE, MENU_RETRY, MENU_TRIES) };
        // a mission has started and the loadout has not been read in it yet (one known from the loadout screen is
        // checked too): open the menu and read it. The HUD shows before the player can open the menu (hellpod,
        // landing), so a try that finds no open menu is retried soon, until the loadout is known, whoever opened it
        if c.auto_menu_scan
            && state == GameState::Mission
            && mission < MENU_OPEN_ROWS
            && menu_tries < tries
            && mission_since.is_some_and(|t| t.elapsed() >= settle)
            && menu_tried.is_none_or(|t: Instant| t.elapsed() >= retry)
        {
            menu_tried = Some(Instant::now());
            let mut e = engine.lock().unwrap_or_else(|p| p.into_inner());
            match e.scan_menu(&c) {
                Ok(_) => {
                    // only presses count as tries: a refused one (game not in front) sent nothing
                    menu_tries += 1;
                    // rows on screen before the menu key and after it: whether the menu really opened
                    let open = e.menu_open_ms.map_or(String::new(), |ms| format!(", open for {ms} ms"));
                    let rows = format!("rows before and after the menu key: {:?}{open}", e.menu_rows);
                    if e.mission_slots() >= MENU_OPEN_ROWS {
                        log(format!("mission start: read the loadout from the menu (try {menu_tries}; {rows})"));
                    } else if menu_tries < tries {
                        log(format!("mission start: the menu did not open (try {menu_tries}; {rows}), trying again"));
                    } else {
                        log(format!("mission start: the menu did not open after {menu_tries} tries ({rows}); open it once, or press Scan"));
                    }
                }
                Err(err) if menu_skip.as_ref() != Some(&err) => {
                    log(format!("mission start: menu read skipped: {err}"));
                    menu_skip = Some(err);
                }
                Err(_) => {}
            }
            let fresh = e.loadout();
            let chosen = e.chosen();
            drop(e);
            if tx.send(Event::Loadout(fresh, chosen)).is_err() {
                return;
            }
            continue; // `l` above predates the menu read
        }
        if l != last {
            log(format!("loadout {}", describe(&l, &names)));
            if tx.send(Event::Loadout(l.clone(), chosen.clone())).is_err() {
                log("plugin loop gone; scan thread stops");
                return;
            }
            last = l;
        }
        if beat.elapsed() >= Duration::from_secs(10) {
            let rows = rows_read.map_or(String::new(), |(n, s)| {
                format!(", {n} rows read at game HUD scale {:.2}", s * hd_scanner::curve::GAME_SCALE_AT_ONE)
            });
            log(format!("heartbeat: {scans} scans, {focused} with the game window visible, last scan {ms:.1} ms{rows}"));
            (beat, scans, focused) = (Instant::now(), 0, 0);
        }
        wake.sleep(Duration::from_secs_f64(c.scan_period), t.elapsed());
    }
}

/// Whether the HUD coming back starts a new mission, with its own menu tries. A death camera, the map or another
/// window hide the HUD within one mission; only an absence the engine takes for the mission's end counts.
fn new_mission(left: Option<Instant>) -> bool {
    left.is_none_or(|t| t.elapsed() >= engine::LOBBY_RESET)
}

/// A development aid for demo videos: with a file named `record-keys` beside the exe, every image and title sent to a
/// key, and every key press, goes to `keys-record.jsonl` there, one JSON object a line with the time (Unix
/// milliseconds) and the key's place, so that a screen recording of the game can be shown with the keys as they were.
struct KeyRecord {
    file: Option<std::fs::File>,
    places: HashMap<String, (u8, u8)>, // context -> (column, row)
}

impl KeyRecord {
    fn open(dir: &std::path::Path) -> KeyRecord {
        let file = dir.join("record-keys").exists().then(|| std::fs::File::create(dir.join("keys-record.jsonl")).ok()).flatten();
        if file.is_some() {
            log("recording the keys to keys-record.jsonl");
        }
        KeyRecord { file, places: HashMap::new() }
    }

    fn place(&mut self, context: &str, at: Option<&streamdeck_rs::Coordinates>) {
        if let Some(c) = at {
            self.places.insert(context.into(), (c.column, c.row));
        }
    }

    fn write(&mut self, what: &str, context: &str, value: &str) {
        let Some(f) = self.file.as_mut() else { return };
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        let at = self.places.get(context).copied();
        let _ = writeln!(f, "{}", json!({ "t": ms, "what": what, "key": at, "value": value }));
    }

    fn sent(&mut self, m: &Out) {
        match m {
            MessageOut::SetImage { context, payload } => self.write("image", context, payload.image.as_deref().unwrap_or("")),
            MessageOut::SetTitle { context, payload } => self.write("title", context, payload.title.as_deref().unwrap_or("")),
            _ => {}
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    set_dpi_aware();
    let dir = std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from)).unwrap_or_default();
    let exe_path = dir.join("hd2-plugin.exe");
    let exe_built = std::fs::metadata(&exe_path).and_then(|m| m.modified()).ok();
    // a redeploy or crash restarts the plugin: keep the previous run's log for diagnosis
    let _ = std::fs::rename(dir.join("hd2-plugin.log"), dir.join("hd2-plugin.prev.log"));
    if let Ok(f) = std::fs::File::create(dir.join("hd2-plugin.log")) {
        let _ = LOG.set((Mutex::new(f), Instant::now()));
    }
    std::panic::set_hook(Box::new(|info| log(format!("panic: {info}"))));
    let Some((port, uuid, event)) = launch_args() else {
        eprintln!("hd2-plugin is started by Stream Deck (expects -port, -pluginUUID, -registerEvent)");
        std::process::exit(2);
    };
    log(format!("start pid {} port {port}", std::process::id()));
    log_job();
    end_older_instances();
    // built in: under the Marketplace's DRM the plugin cannot read its own files
    let data = Data::Embedded;

    let socket = match StreamDeckSocket::<Value, Value, Value, Value>::connect(port, event, uuid.clone()).await {
        Ok(s) => s,
        Err(e) => {
            log(format!("cannot connect to Stream Deck: {e}"));
            std::process::exit(1);
        }
    };
    let (mut sink, mut stream) = socket.split();

    let engine = match Engine::new(&data) {
        Ok(e) => Arc::new(Mutex::new(e)),
        Err(e) => {
            log(format!("cannot load data: {e}"));
            let _ = sink.send(MessageOut::LogMessage { payload: LogMessagePayload { message: format!("hd2-plugin: {e}") } }).await;
            std::process::exit(1);
        }
    };
    let catalog = catalog(&engine.lock().unwrap().matcher);
    let names: Vec<String> = catalog.iter().map(|s| s.name.clone()).collect();
    log(format!("loaded {} stratagems", catalog.len()));
    let cfg = Arc::new(Mutex::new(Config::default()));
    let by_hand = Arc::new(Mutex::new(Config::default()));
    let (tx, mut rx) = mpsc::unbounded_channel::<Event>();
    let wake = Arc::new(Wake::default());
    {
        let (engine, cfg, tx, wake) = (engine.clone(), cfg.clone(), tx.clone(), wake.clone());
        let by_hand = by_hand.clone();
        std::thread::spawn(move || scan_thread(engine, cfg, by_hand, tx, names, wake));
    }

    let _ = sink.send(MessageOut::GetGlobalSettings { context: uuid.clone() }).await;
    std::thread::spawn(warm_digits);
    let mut record = KeyRecord::open(&dir);
    let mut p = Plugin {
        keys: HashMap::new(),
        loadout: Vec::new(),
        chosen: Vec::new(),
        catalog,
        icons: HashMap::new(),
        setups: HashMap::new(),
        frame: 0,
        state: GameState::Missing,
        standby: false,
        seconds: true,
        flashes: HashMap::new(),
        cooling: Vec::new(),
    };
    let mut panel_said = String::new(); // what the Scan key's panel was last told, to log it once
    let mut anim = tokio::time::interval(ANIM);
    // after a stall (Stream Deck slow to take pictures), ticks caught up in a burst would race the animations
    anim.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut flash_tick = tokio::time::interval(FLASH_TICK);
    flash_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // what each key last got, (context, is title) -> value: Stream Deck falls behind if sent the same again and again
    let mut shown: HashMap<(String, bool), String> = HashMap::new();

    loop {
        let out: Vec<Out> = tokio::select! {
            msg = stream.next() => match msg {
                None => {
                    log("Stream Deck closed the connection; exiting");
                    break;
                }
                Some(Err(e)) => {
                    log(format!("bad message: {e}"));
                    continue;
                }
                Some(Ok(m)) => match m {
                    Message::WillAppear { action, context, payload, .. } => {
                        record.place(&context, payload.coordinates.as_ref());
                        shown.retain(|(c, _), _| *c != context);
                        p.register(&action, &context, &payload.settings)
                    }
                    Message::DidReceiveSettings { action, context, payload, .. } => {
                        shown.retain(|(c, _), _| *c != context);
                        p.register(&action, &context, &payload.settings)
                    }
                    Message::WillDisappear { context, .. } => {
                        shown.retain(|(c, _), _| *c != context);
                        p.keys.remove(&context);
                        vec![]
                    }
                    Message::DidReceiveGlobalSettings { payload } => {
                        let saved = Config::from_json(&payload.settings);
                        let keys = engine.lock().unwrap_or_else(|p| p.into_inner()).game_keys();
                        *by_hand.lock().unwrap() = saved.clone();
                        *cfg.lock().unwrap() = saved.with_game_keys(keys.as_ref());
                        log(format!("settings: {:?}", cfg.lock().unwrap()));
                        let seconds = cfg.lock().unwrap().cooldown_seconds;
                        if seconds != p.seconds {
                            p.seconds = seconds;
                            p.paint_slots()
                        } else {
                            vec![]
                        }
                    }
                    // "Report a bug" in a key's panel: the panel opens the link and copies the logs
                    Message::SendToPlugin { action, context, payload } if payload.get("report").is_some() => {
                        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
                        let (url, logs) = bug_report(env!("CARGO_PKG_VERSION"), &read("hd2-plugin.log"), &read("hd2-plugin.prev.log"));
                        log("bug report asked from the panel");
                        vec![MessageOut::SendToPropertyInspector { action, context, payload: json!({ "report": { "url": url, "logs": logs } }) }]
                    }
                    // the Scan key's panel shows the game size the plugin found, next to the size setting
                    // also asked for every two seconds while the panel is open, to follow the game's settings
                    Message::PropertyInspectorDidAppear { action, context, .. } | Message::SendToPlugin { action, context, .. }
                        if action == SCAN =>
                    {
                        let c = cfg.lock().unwrap().clone();
                        let Some((detected, hud)) = scan_panel_snapshot(&engine, &c, p.standby) else {
                            // The panel polls again. Keep its last reading while capture owns the engine.
                            continue;
                        };
                        // asked every two seconds: said once per change
                        let said = format!("{detected:?} {hud}");
                        if said != panel_said {
                            log(format!("panel told: game size {detected:?}, game settings {hud}"));
                            panel_said = said;
                        }
                        vec![MessageOut::SendToPropertyInspector { action, context, payload: json!({ "detected": detected, "hud": hud }) }]
                    }
                    Message::KeyDown { action, context, .. } => {
                        record.write("press", &context, &action);
                        let c = cfg.lock().unwrap().clone();
                        let tx = tx.clone();
                        match action.as_str() {
                            SLOT => {
                                let slot = p.keys.get(&context).map_or(usize::MAX, |k| k.slot);
                                match p.view(slot) {
                                    // nothing there, or the game would refuse it right now
                                    None => p.flash(&context, Flash::Denied),
                                    // a cooldown about to end lets the press through (see NEAR_READY)
                                    Some(v) if !c.no_cooldown_lock && !callable(&v, Instant::now()) => {
                                        let left = v.ready.map_or(String::new(), |r| {
                                            let secs = r.at.saturating_duration_since(Instant::now()).as_secs_f32();
                                            format!(", {secs:.1} s left by {}", if r.timed { "the timer" } else { "the fill" })
                                        });
                                        log(format!("slot {} pressed while {:?}{left}", slot + 1, v.status));
                                        p.flash(&context, Flash::Denied)
                                    }
                                    Some(v) => {
                                        let code = v.code.clone().unwrap_or_else(|| p.catalog[v.index].code.clone());
                                        let shown = if v.code.is_some() { ", as the menu shows it" } else { "" };
                                        // not ready as read, and sent anyway (no cooldown lock): the game may well refuse
                                        // it, so nothing is thrown after it and the slot keeps its status
                                        let sure = callable(&v, Instant::now());
                                        let unsure = if sure { String::new() } else { format!(", while {:?}: no cooldown lock", v.status) };
                                        log(format!("calling {} ({code}{shown}){unsure}", p.catalog[v.index].name));
                                        let (engine, wake) = (engine.clone(), wake.clone());
                                        tokio::task::spawn_blocking(move || {
                                            let open = c.menu_mode != "hold" && engine.lock().unwrap_or_else(|p| p.into_inner()).menu_showing(&c);
                                            let result = engine::fire(&code, &c, c.auto_throw && sure, open);
                                            if result.is_ok() {
                                                let mut e = engine.lock().unwrap_or_else(|p| p.into_inner());
                                                if sure && e.mark_called(v.index) {
                                                    let _ = tx.send(Event::Loadout(e.loadout(), e.chosen()));
                                                }
                                                drop(e);
                                                wake.burst();
                                            }
                                            let _ = tx.send(Event::Done { context, result });
                                        });
                                        vec![]
                                    }
                                }
                            }
                            // call every one of its loadout stratagems that is ready, in order, throwing each before the
                            // next; the others are skipped. A key of one stratagem throws only as a slot key does.
                            SETUP => {
                                let picked = p.keys.get(&context).map(|k| k.loadout.clone()).unwrap_or_default();
                                let throw = setup_throws(picked.len(), c.auto_throw);
                                let now = Instant::now();
                                let calls: Vec<(usize, String, String)> = picked
                                    .iter()
                                    .filter_map(|&k| if let Place::At(s) = p.loadout_slot(k) { p.view(s) } else { None })
                                    .filter(|v| callable(v, now))
                                    .map(|v| (v.index, v.code.unwrap_or_else(|| p.catalog[v.index].code.clone()), p.catalog[v.index].name.clone()))
                                    .collect();
                                if picked.len() > 1 && c.throw_key.is_empty() {
                                    log("stratagem setup refused: it throws each stratagem, so it needs the throw key (set it on the Scan key)");
                                    p.flash(&context, Flash::Denied)
                                } else if calls.is_empty() {
                                    log("stratagem setup refused: none of its stratagems is ready");
                                    p.flash(&context, Flash::Denied)
                                } else {
                                    log(format!(
                                        "stratagem setup: calling {}{}",
                                        calls.iter().map(|(_, code, name)| format!("{name} ({code})")).collect::<Vec<_>>().join(", then "),
                                        if throw { "" } else { ", not thrown" }
                                    ));
                                    let (engine, wake) = (engine.clone(), wake.clone());
                                    tokio::task::spawn_blocking(move || {
                                        let mut result = Ok(());
                                        for (k, (index, code, _)) in calls.iter().enumerate() {
                                            if k > 0 {
                                                std::thread::sleep(SETUP_GAP);
                                            }
                                            let open = c.menu_mode != "hold" && engine.lock().unwrap_or_else(|p| p.into_inner()).menu_showing(&c);
                                            result = engine::fire(code, &c, throw, open);
                                            if result.is_err() {
                                                break;
                                            }
                                            let mut e = engine.lock().unwrap_or_else(|p| p.into_inner());
                                            if e.mark_called(*index) {
                                                let _ = tx.send(Event::Loadout(e.loadout(), e.chosen()));
                                            }
                                            drop(e);
                                            wake.burst();
                                        }
                                        let _ = tx.send(Event::Done { context, result });
                                    });
                                    vec![]
                                }
                            }
                            // the game is not running: start it through Steam; scanning resumes once it runs.
                            // Started some other way since the last check: no second launch, just scan now.
                            SCAN if p.standby && hd_scanner::capture::running(&c.process_name) => {
                                log("start pressed while the game runs: scanning now");
                                wake.recheck();
                                vec![MessageOut::ShowOk { context }]
                            }
                            SCAN if p.standby => {
                                log(format!("starting the game: {STEAM_LAUNCH}"));
                                match std::process::Command::new("explorer.exe").arg(STEAM_LAUNCH).spawn() {
                                    Ok(_) => vec![MessageOut::ShowOk { context }],
                                    Err(e) => {
                                        log(format!("cannot start the game: {e}"));
                                        vec![MessageOut::ShowAlert { context }]
                                    }
                                }
                            }
                            SCAN => {
                                let engine = engine.clone();
                                tokio::task::spawn_blocking(move || {
                                    let mut e = engine.lock().unwrap_or_else(|p| p.into_inner());
                                    let result = e.scan_menu(&c).map(|_| ());
                                    let _ = tx.send(Event::Loadout(e.loadout(), e.chosen()));
                                    let _ = tx.send(Event::Done { context, result });
                                });
                                vec![]
                            }
                            CLEAR => {
                                let mut e = engine.lock().unwrap_or_else(|p| p.into_inner());
                                e.clear();
                                p.loadout = e.loadout();
                                p.chosen = e.chosen();
                                log("loadout cleared");
                                let mut out = p.paint_slots();
                                out.push(MessageOut::ShowOk { context });
                                out
                            }
                            _ => vec![],
                        }
                    }
                    _ => vec![],
                },
            },
            Some(ev) = rx.recv() => match ev {
                Event::Loadout(mut l, mut chosen) => {
                    // readings queue up while Stream Deck takes the pictures: only the newest is drawn
                    while let Ok(next) = rx.try_recv() {
                        match next {
                            Event::Loadout(nl, nc) => (l, chosen) = (nl, nc),
                            other => {
                                let _ = tx.send(other);
                                break;
                            }
                        }
                    }
                    if l != p.loadout || chosen != p.chosen {
                        p.loadout = l;
                        p.chosen = chosen;
                        p.paint_slots()
                    } else {
                        vec![]
                    }
                }
                Event::State(s) => {
                    let lobby = |s: GameState| s == GameState::Lobby;
                    let was = std::mem::replace(&mut p.state, s);
                    // the slots grey out on leaving the mission HUD, and come back on returning to it
                    if lobby(was) != lobby(s) { p.paint_where(|_| true) } else { p.paint_where(|k| k.action == SCAN) }
                }
                Event::Standby(on) => {
                    p.standby = on;
                    p.paint_where(|_| true)
                }
                Event::Done { context, result: Ok(()) } => p.flash(&context, Flash::Launch),
                Event::Done { context, result: Err(e) } => {
                    log(format!("key action failed: {e}"));
                    let mut out = p.flash(&context, Flash::Denied);
                    out.push(MessageOut::LogMessage { payload: LogMessagePayload { message: format!("hd2-plugin: {e}") } });
                    out
                }
            },
            _ = flash_tick.tick(), if !p.flashes.is_empty() => {
                let playing: Vec<String> = p.flashes.keys().cloned().collect();
                p.flashes.retain(|_, (_, at)| at.elapsed() < FLASH_FOR);
                playing.iter().flat_map(|c| p.paint(c)).collect()
            }
            _ = anim.tick() => {
                p.frame += 1;
                // build.ps1 renames the running exe aside and puts a new build in its place: hand over to it
                // (a running process keeps reporting its original path, so the file's timestamp is compared).
                // Only a timestamp read and different counts: an exe that can't be read (missing for a moment
                // during a copy, or shielded, as a DRM-protected install may be) is no new build.
                let modified = || std::fs::metadata(&exe_path).and_then(|m| m.modified()).ok();
                if p.frame.is_multiple_of(10) && exe_built.zip(modified()).is_some_and(|(built, now)| built != now) {
                    log("a new build replaced this exe; exiting so Stream Deck starts it");
                    std::process::exit(0);
                }
                // acquiring tiles step every 600 ms, the radar every 200 ms; nothing moves in standby
                let step_acquiring = p.frame.is_multiple_of(3) && !p.standby;
                let (state, standby) = (p.state, p.standby);
                let acquiring: Vec<usize> = (0..SLOT_MAX).filter(|&s| p.is_acquiring(s)).collect();
                let waiting: Vec<usize> = (0..LOADOUT_SIZE).filter(|&k| p.loadout_slot(k) == Place::Waiting).collect();
                let mut out = p.paint_where(|k| {
                    (k.action == SCAN && !standby && state != GameState::Missing)
                        || (step_acquiring && k.action == SLOT && acquiring.contains(&k.slot))
                        || (step_acquiring && k.action == SETUP && k.loadout.iter().any(|n| waiting.contains(n)))
                });
                {
                    let counting: Vec<String> = p.keys.iter().filter(|(_, k)| p.counts_down(k)).map(|(c, _)| c.clone()).collect();
                    out.extend(counting.iter().flat_map(|c| p.paint(c)));
                }
                for c in p.cooled() {
                    out.extend(p.flash(&c, Flash::Ready));
                }
                out
            }
        };
        for m in out {
            let last = match &m {
                MessageOut::SetImage { context, payload } => Some(((context.clone(), false), payload.image.clone().unwrap_or_default())),
                MessageOut::SetTitle { context, payload } => Some(((context.clone(), true), payload.title.clone().unwrap_or_default())),
                _ => None,
            };
            if let Some((k, v)) = last {
                if shown.get(&k) == Some(&v) {
                    continue;
                }
                shown.insert(k, v);
            }
            record.sent(&m);
            if sink.send(m).await.is_err() {
                log("send to Stream Deck failed; exiting");
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use super::*;
    use hd_scanner::engine::Badge;
    use hd_scanner::img::Img;

    #[test]
    fn scan_panel_skips_a_busy_engine_and_recovers_on_the_next_poll() {
        let engine = Mutex::new(Engine::new(&Data::Embedded).expect("built in"));
        let config = Config::default();

        let capture = engine.lock().unwrap();
        assert!(scan_panel_snapshot(&engine, &config, true).is_none());
        drop(capture);

        let (detected, hud) = scan_panel_snapshot(&engine, &config, true).expect("engine is free");
        assert!(detected.is_none());
        assert!(hud.get("scale").is_some());
    }

    /// Reinforce's key picture, as the plugin makes it.
    fn icon() -> Vec<u8> {
        static ICON: OnceLock<Vec<u8>> = OnceLock::new();
        ICON.get_or_init(|| {
            let m = Matcher::load(&Data::Embedded).expect("built in");
            catalog(&m).into_iter().find(|s| s.name == "Reinforce").expect("Reinforce").png
        })
        .clone()
    }

    fn sv(index: usize, status: Status, fill: f32, badge: Option<Badge>) -> SlotView {
        SlotView { index, status, fill, badge, ready: None, code: None, prefilled: false }
    }

    #[test]
    fn a_bug_report_fits_a_link_and_hides_the_account() {
        let line = |i: usize| {
            format!("[{i:>9.3}] mission start: the menu did not open (try {i}; rows before and after the menu key: [1, 1]), trying again\n")
        };
        let log = format!(
            "[    0.000] start pid 1 port 2\n[    2.305] settings: Config {{ auto_scan: true }}\n\
             [    2.400] game position from Some(Window), 2560x1440\n\
             [    3.000] loadout 1: Reinforce Ready 0%\n\
             [    4.000] cannot read the game: C:\\Users\\Jane Doe\\AppData and \"C:\\\\Users\\\\Jane Doe\\\\x\"\n{}",
            (0..200).map(line).collect::<String>()
        );
        let (url, logs) = bug_report("1.2.3", &log, "[    0.000] the run before\n");
        assert!(url.starts_with(ISSUES) && url.len() <= REPORT_URL, "{} characters", url.len());
        for shown in ["Plugin%201.2.3", "settings%3A%20Config", "game%20position%20from", "try%20199", "Full%20log"] {
            assert!(url.contains(shown), "{shown} is not in {url}");
        }
        assert!(!url.contains("loadout") && !url.contains("try%20100%3B"), "only the latest telling lines");
        assert!(!url.contains("Jane") && !logs.contains("Jane"), "the account's name stays out");
        assert!(logs.contains("C:\\Users\\user\\AppData") && logs.contains("C:\\\\Users\\\\user\\\\x"));
        assert!(logs.contains("loadout 1: Reinforce") && logs.contains("the run before"));
        assert!(logs.len() <= REPORT_LOG + REPORT_PREV_LOG + 300);
    }

    #[test]
    fn the_tail_of_a_log_starts_on_a_line() {
        assert_eq!(tail("one\ntwo\nthree", 100), "one\ntwo\nthree");
        assert_eq!(tail("one\ntwo\nthree", 8), "three");
        assert_eq!(tail("one\ntwo\nthree", 9), "two\nthree");
        assert_eq!(tail("é\né", 2), "é");
    }

    #[test]
    fn a_short_hud_gap_keeps_the_mission_and_its_menu_tries() {
        assert!(new_mission(None), "the first HUD seen");
        assert!(!new_mission(Some(Instant::now())), "a death camera or the map");
        assert!(!new_mission(Some(Instant::now() - engine::LOBBY_RESET + Duration::from_secs(1))));
        assert!(new_mission(Some(Instant::now() - engine::LOBBY_RESET)), "the mission ended");
    }

    fn plugin(loadout: Loadout) -> Plugin {
        let catalog = vec![Stratagem { name: "Reinforce".into(), code: "UDRLU".into(), png: icon(), mission: true }];
        Plugin {
            keys: HashMap::new(),
            loadout,
            chosen: Vec::new(),
            catalog,
            icons: HashMap::new(),
            setups: HashMap::new(),
            frame: 0,
            state: GameState::Missing,
            standby: false,
            seconds: true,
            flashes: HashMap::new(),
            cooling: Vec::new(),
        }
    }

    /// The SVG text inside a data URL.
    fn svg(url: &str) -> String {
        let b64 = url.strip_prefix("data:image/svg+xml;base64,").unwrap_or_else(|| panic!("not an SVG data URL: {url:.40}"));
        String::from_utf8(B64.decode(b64).expect("base64")).expect("utf-8")
    }

    /// Balanced tags, quoted attributes, and no leftovers of a format! template.
    fn assert_well_formed(svg: &str) {
        assert!(svg.starts_with("<svg ") && svg.trim_end().ends_with("</svg>"), "{svg}");
        assert!(svg.contains(r#"xmlns="http://www.w3.org/2000/svg""#) && svg.contains(r#"viewBox="0 0 144 144""#), "{svg}");
        assert!(!svg.contains(['{', '}']) && !svg.contains("NaN") && !svg.contains("inf"), "{svg}");
        let mut open = Vec::new();
        let mut rest = svg;
        while let Some(start) = rest.find('<') {
            assert!(rest[..start].trim().is_empty(), "text outside tags: {:?}", &rest[..start]);
            let end = start + rest[start..].find('>').expect("unclosed '<'");
            let tag = &rest[start + 1..end];
            assert!(!tag.contains('<') && tag.matches('"').count().is_multiple_of(2), "bad tag <{tag}>");
            if let Some(name) = tag.strip_prefix('/') {
                assert_eq!(open.pop(), Some(name.trim()), "closing </{name}>");
            } else if !tag.ends_with('/') {
                open.push(tag.split_whitespace().next().expect("tag name"));
            }
            rest = &rest[end + 1..];
        }
        assert!(rest.trim().is_empty() && open.is_empty(), "unclosed {open:?}");
    }

    fn decode(png_bytes: &[u8]) -> (usize, usize, Vec<u8>) {
        let mut reader = png::Decoder::new(std::io::Cursor::new(png_bytes)).read_info().expect("png");
        let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).expect("frame");
        assert_eq!((info.color_type, info.bit_depth), (png::ColorType::Rgba, png::BitDepth::Eight));
        buf.truncate(info.buffer_size());
        (info.width as usize, info.height as usize, buf)
    }

    #[test]
    fn a_press_goes_through_only_near_the_end_of_a_cooldown() {
        use hd_scanner::engine::ReadyAt;
        let now = Instant::now();
        let cooling = |secs: f32, timed: bool| SlotView {
            ready: Some(ReadyAt { at: now + Duration::from_secs_f32(secs), timed }),
            ..sv(0, Status::Cooldown, 0.1, None)
        };
        // estimated from the fill: in seconds left, whatever the cooldown's length (it used to be 5% of the fill,
        // 15 s of a 300 s cooldown)
        assert!(near_ready(&cooling(1.4, false), now));
        assert!(!near_ready(&cooling(1.6, false), now));
        assert!(!near_ready(&cooling(9.0, false), now));
        // a timer read on screen: only a few hundred milliseconds early
        assert!(near_ready(&cooling(0.25, true), now));
        assert!(!near_ready(&cooling(0.5, true), now));
        assert!(!near_ready(&cooling(1.4, true), now));
        assert!(near_ready(&cooling(0.0, true), now + Duration::from_secs(1)), "past the end");
        // nothing else counts as near ready
        assert!(!near_ready(&sv(0, Status::Cooldown, 0.0, None), now), "no estimate");
        let active = SlotView { status: Status::Active, ..cooling(0.1, true) };
        assert!(!near_ready(&active, now));
    }

    #[test]
    fn describe_lists_each_slot() {
        let names = vec!["Reinforce".to_string(), "Orbital Laser".to_string()];
        let l: Loadout = vec![Some(sv(0, Status::Ready, 0.0, None)), None, Some(sv(1, Status::Cooldown, 0.5, None))];
        assert_eq!(describe(&l, &names), "1: Reinforce Ready 0% | 2: ? | 3: Orbital Laser Cooldown 50%");
        assert_eq!(describe(&vec![Some(sv(1, Status::Unavailable, 1.0, None))], &names), "1: Orbital Laser Unavailable 100%");
        assert_eq!(describe(&vec![], &names), "");
    }

    #[test]
    fn a_flash_draws_over_the_icon_and_ends() {
        let url = data_url("image/png", &icon());
        for flash in [Flash::Launch, Flash::Denied, Flash::Ready] {
            let mid = flash_png(&url, flash, 0.25).expect("drawn");
            let (w, h, px) = decode(&B64.decode(mid.strip_prefix("data:image/png;base64,").unwrap()).unwrap());
            assert_eq!((w, h), (144, 144), "{flash:?}");
            assert_ne!(px, decode(&icon()).2, "{flash:?}: something drawn");
        }
        assert_eq!(flash_png("data:image/svg+xml;base64,", Flash::Launch, 0.5), None, "an SVG is left alone");
        let mut p = plugin(vec![Some(sv(0, Status::Ready, 0.0, None))]);
        p.register(SLOT, "k", &json!({ "slot": 1 }));
        p.register(SCAN, "scan", &json!({}));
        assert!(matches!(p.flash("k", Flash::Launch)[0], MessageOut::SetImage { .. }));
        assert!(matches!(p.flash("scan", Flash::Launch)[..], [MessageOut::ShowOk { .. }]), "Stream Deck's check on other keys");
        p.flashes.insert("k".into(), (Flash::Launch, Instant::now() - FLASH_FOR));
        assert_eq!(p.flashed("k", "x".into()), "x", "over");
        assert!(p.flash("scan", Flash::Ready).is_empty(), "nothing of Stream Deck's for a cooldown over");
    }

    #[test]
    fn a_key_whose_cooldown_ends_is_told_once() {
        let mut p = plugin(vec![Some(sv(0, Status::Cooldown, 0.5, None)), Some(sv(0, Status::Ready, 0.0, None))]);
        p.state = GameState::Mission;
        p.register(SLOT, "a", &json!({ "slot": 1 }));
        p.register(SLOT, "b", &json!({ "slot": 2 }));
        assert!(p.cooled().is_empty(), "still cooling");
        p.loadout[0] = Some(sv(0, Status::Ready, 0.0, None));
        assert_eq!(p.cooled(), ["a"], "the one that was cooling, not the one ready all along");
        assert!(p.cooled().is_empty(), "once");
        // called in again, then the ship: a key that stops showing a cooldown without showing ready says nothing
        p.loadout[0] = Some(sv(0, Status::Cooldown, 0.5, None));
        p.cooled();
        p.state = GameState::Lobby;
        assert!(p.cooled().is_empty());
    }

    #[test]
    fn data_url_is_base64() {
        assert_eq!(data_url("image/png", b"abc"), "data:image/png;base64,YWJj");
        assert_eq!(data_url("image/svg+xml", b""), "data:image/svg+xml;base64,");
    }

    #[test]
    fn acquiring_lights_one_more_arc_per_step() {
        let mut seen = Vec::new();
        for step in 0..=3 {
            let s = svg(&acquiring(step, false));
            assert_well_formed(&s);
            assert_eq!(s.matches(r#" opacity="1""#).count(), step, "step {step}");
            assert_eq!(s.matches(r#" opacity="0.2""#).count(), 3 - step, "step {step}");
            assert!(s.contains("#c9b269") && !s.contains(IDLE_FRAME));
            seen.push(s);
        }
        seen.dedup();
        assert_eq!(seen.len(), 4, "every step draws differently");
    }

    #[test]
    fn acquiring_in_standby_is_grey_and_still() {
        let idle: Vec<String> = (0..4).map(|step| svg(&acquiring(step, true))).collect();
        assert!(idle.iter().all(|s| s == &idle[0]), "standby does not animate");
        assert_well_formed(&idle[0]);
        assert_eq!(idle[0].matches(r#" opacity="1""#).count(), 3, "all arcs lit");
        assert!([IDLE_FRAME, IDLE_INNER, IDLE_INK].iter().all(|c| idle[0].contains(c)));
        assert!(!idle[0].contains("#c9b269") && !idle[0].contains("#ffffee"));
    }

    #[test]
    fn radar_turns_its_sweep_in_the_given_colour() {
        for (angle, ink) in [(0, "#8a8a8a"), (90, "#7be07b"), (330, "#ffd23f")] {
            let s = svg(&radar(angle, ink));
            assert_well_formed(&s);
            assert!(s.contains(&format!("rotate({angle})")) && s.contains(&format!(r#"fill="{ink}""#)), "{s}");
        }
        assert_ne!(radar(0, "#7be07b"), radar(30, "#7be07b"));
    }

    #[test]
    fn start_icon_and_blank_are_valid_svg() {
        let start = svg(&start_icon());
        assert_well_formed(&start);
        assert!(start.contains("#ffd23f"));
        assert_ne!(start_icon(), radar(0, "#ffd23f"));
        let b = svg(&blank());
        assert_well_formed(&b);
        assert!(b.contains(r##"fill="#000""##));
    }

    #[test]
    fn clear_icon_greys_out_in_standby() {
        assert_eq!(svg(&clear_icon(false)), CLEAR_SVG);
        assert_well_formed(CLEAR_SVG);
        let idle = svg(&clear_icon(true));
        assert_well_formed(&idle);
        for (live, grey) in [("#dc6455", IDLE_FRAME), ("#190301", IDLE_INNER), ("#ffffee", IDLE_INK)] {
            assert!(CLEAR_SVG.contains(live), "clear.svg no longer uses {live}: update clear_icon");
            assert!(!idle.contains(live) && idle.contains(grey), "{live} -> {grey}");
        }
    }

    #[test]
    fn icon_png_passes_the_icon_through_when_nothing_is_drawn() {
        let file = icon();
        for v in [
            sv(0, Status::Ready, 0.0, None),
            sv(0, Status::Unknown, 0.7, None),
            sv(0, Status::Cooldown, 0.0, None),
            sv(0, Status::Active, 0.0, None),
        ] {
            let out = icon_png(&file, &v, None).expect("the icon");
            assert!(matches!(out, Cow::Borrowed(b) if std::ptr::eq(b, &file[..])), "{v:?}: not the very same bytes");
        }
        // a broken picture goes through when nothing is drawn on it, and gives none to draw on
        assert_eq!(icon_png(b"not a png", &sv(0, Status::Ready, 0.0, None), None).as_deref(), Some(&b"not a png"[..]));
        assert_eq!(icon_png(b"not a png", &sv(0, Status::Unavailable, 1.0, None), None), None);
        // not 8-bit RGBA: passed through untouched rather than drawn on
        let grey = Data::Embedded.read("status/arrow_up.png").expect("built in");
        assert_eq!(icon_png(&grey, &sv(0, Status::Cooldown, 0.5, None), None).as_deref(), Some(&grey[..]));
    }

    /// Each key shows its stratagem's icon as the matcher draws it from the game's texture, 144x144, as
    /// an 8-bit RGBA picture that icon_png can draw on.
    #[test]
    fn every_key_shows_its_stratagems_game_icon() {
        let m = Matcher::load(&Data::Embedded).expect("the catalog from the built-in data");
        let c = catalog(&m);
        assert_eq!(c.len(), m.catalog.len());
        for (i, (s, from)) in c.iter().zip(&m.catalog).enumerate() {
            assert_eq!((s.name.as_str(), s.code.as_str()), (from.name.as_str(), from.code.as_str()));
            let (w, h, px) = decode(&s.png);
            assert_eq!((w, h), (ICON_SIZE, ICON_SIZE), "{}", s.name);
            let want = m.icon(i);
            let rgb = px.chunks(4).flat_map(|p| [p[0], p[1], p[2]]);
            assert!(rgb.zip(&want.px).all(|(a, b)| (a as f32 - b).abs() <= 0.5), "{}: not the game's icon", s.name);
            assert!(px.chunks(4).all(|p| p[3] == 255), "{}: not opaque", s.name);
        }
    }

    #[test]
    fn icon_png_draws_the_fill_from_the_right_end() {
        let (w, h, src) = decode(&icon());
        let fill = FILL.map(|c| c as u8);
        let cream = CREAM.map(|c| c as u8);
        // (status, fill, rows covered, rows that must stay untouched; the edge line takes a row more)
        let cases = [
            (Status::Cooldown, 0.5, 72..h, 0..71),
            (Status::Active, 0.25, 0..36, 37..h),
            (Status::Unavailable, 0.0, 0..h, 0..0),
            (Status::Unavailable, 0.4, 0..h, 0..0),
        ];
        for (status, f, covered, clean) in cases {
            let (ow, oh, px) = decode(&icon_png(&icon(), &sv(0, status, f, None), None).expect("drawn"));
            assert_eq!((ow, oh), (w, h), "{status:?}: same size as the icon");
            for y in 0..h {
                for x in 0..w {
                    let p = (y * w + x) * 4;
                    let (got, was) = (&px[p..p + 4], &src[p..p + 4]);
                    assert_eq!(got[3], was[3], "{status:?} ({x},{y}): alpha kept");
                    if clean.contains(&y) {
                        assert_eq!(got, was, "{status:?} ({x},{y}) changed");
                    } else if covered.contains(&y) {
                        assert!(got[..3] == fill || got[..3] == cream, "{status:?} ({x},{y}) = {got:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn icon_png_redraws_the_badge_in_the_corner() {
        let (w, h, src) = decode(&icon());
        // a 3x5 block of ink stands in for a digit
        let badge = Badge { hash: 7, w: 3, h: 5, bits: Arc::new(vec![true; 15]), number: None };
        let (_, _, px) = decode(&icon_png(&icon(), &sv(0, Status::Ready, 0.0, Some(badge)), None).expect("drawn"));
        // (3 + 2 * 7) x (5 + 2 * 5) game pixels at 144 / 57 key pixels each
        let (bw, bh) = (43, 38);
        let at = |x: usize, y: usize| &px[(y * w + x) * 4..(y * w + x) * 4 + 4];
        for y in 0..h {
            for x in 0..w {
                if x < w - bw || y < h - bh {
                    assert_eq!(at(x, y), &src[(y * w + x) * 4..(y * w + x) * 4 + 4], "({x},{y}) outside the badge changed");
                } else {
                    assert_eq!(at(x, y)[3], 255, "badge is opaque");
                }
            }
        }
        assert_eq!(at(w - bw, h - bh)[..3], BADGE_BG.map(|c| c as u8), "margin is the badge colour");
        assert_eq!(at(w - 1, h - 1)[..3], BADGE_BG.map(|c| c as u8));
        assert_eq!(at(w - bw + 21, h - bh + 19)[..3], BADGE_INK.map(|c| c as u8), "digit ink in the middle");
    }

    #[test]
    fn a_badge_read_as_a_number_is_drawn_with_clean_digits() {
        let (w, h, src) = decode(&icon());
        // a "1" of the game's size (8x14 at 1440p): drawn as the glyph, not as the blocks of the capture
        let badge = Badge { hash: 1, w: 8, h: 14, bits: Arc::new(vec![false; 112]), number: Some("1".into()) };
        let (_, _, px) = decode(&icon_png(&icon(), &sv(0, Status::Ready, 0.0, Some(badge)), None).expect("drawn"));
        let at = |x: usize, y: usize| -> [u8; 3] { std::array::from_fn(|c| px[(y * w + x) * 4 + c]) };
        let (bw, bh) = (((8.0 + 14.0) * 144.0 / 57.0_f32).round() as usize, ((14.0 + 10.0) * 144.0 / 57.0_f32).round() as usize);
        let (ox, oy) = (w - bw, h - bh);
        assert_eq!(at(ox + 1, oy + 1), BADGE_BG.map(|c| c as u8), "the badge's margin");
        // the 1's stem, down the middle of the digit's place, is ink; beside it, cream
        let (dx, dy) = ((7.0 * 144.0 / 57.0_f32).round() as usize, (5.0 * 144.0 / 57.0_f32).round() as usize);
        let stem_x = (ox + dx..w - dx).find(|&x| at(x, oy + dy + 18) == BADGE_INK.map(|c| c as u8)).expect("ink across the stem");
        assert!((stem_x as f32) > (ox + dx) as f32 + 4.0, "the stem, not the box's edge: {stem_x}");
        // partly inked pixels at the stem's edges: smooth, not blocky
        let row: Vec<[u8; 3]> = (ox + dx..w - dx).map(|x| at(x, oy + dy + 18)).collect();
        assert!(row.iter().any(|p| p[0] > BADGE_INK[0] as u8 + 10 && p[0] < BADGE_BG[0] as u8 - 10), "antialiased edges");
        let _ = src;
    }

    #[test]
    fn acquiring_until_the_open_menu_is_read() {
        let v = |i| Some(sv(i, Status::Ready, 0.0, None));
        // nothing read yet: every key waits
        let p = plugin(vec![]);
        assert!((0..12).all(|s| p.is_acquiring(s)));
        // only the closed HUD's few rows so far: unread keys keep waiting, past the end too
        let p = plugin(vec![v(0), None, v(0)]);
        assert_eq!((0..6).map(|s| p.is_acquiring(s)).collect::<Vec<_>>(), [false, true, false, true, true, true]);
        // the open menu was read (4 or more slots): gaps inside it wait, keys past it are blank
        let p = plugin(vec![v(0), v(0), v(0), None, v(0)]);
        assert_eq!((0..7).map(|s| p.is_acquiring(s)).collect::<Vec<_>>(), [false, false, false, true, false, false, false]);
    }

    fn image_of(out: &Out) -> &str {
        match out {
            MessageOut::SetImage { payload, .. } => payload.image.as_deref().expect("image"),
            other => panic!("expected SetImage, got {other:?}"),
        }
    }

    fn title_of(out: &Out) -> &str {
        match out {
            MessageOut::SetTitle { payload, .. } => payload.title.as_deref().expect("title"),
            other => panic!("expected SetTitle, got {other:?}"),
        }
    }

    /// A plugin with the whole catalog and the named stratagems in the menu, all ready; "" is a slot not read yet.
    fn plugin_with(menu: &[&str]) -> Plugin {
        static CATALOG: OnceLock<Vec<Stratagem>> = OnceLock::new();
        let all = CATALOG.get_or_init(|| catalog(&Matcher::load(&Data::Embedded).expect("built in"))).clone();
        let index = |name: &str| all.iter().position(|s| s.name == name).unwrap_or_else(|| panic!("no {name}"));
        let loadout = menu
            .iter()
            .map(|&n| {
                (!n.is_empty()).then(|| SlotView {
                    index: index(n),
                    status: Status::Ready,
                    fill: 0.0,
                    badge: None,
                    ready: None,
                    code: None,
                    prefilled: false,
                })
            })
            .collect();
        let mut p = plugin(loadout);
        p.catalog = all;
        p
    }

    const MENU: [&str; 7] =
        ["Reinforce", "SoS Beacon", "Resupply", "Orbital Laser", "LAS-98 Laser Cannon", "LIFT-182 Warp Pack", "M-102 Gunner FRV"];

    #[test]
    fn a_stratagem_setup_key_keeps_one_to_four_loadout_stratagems_and_saves_a_default() {
        let mut p = plugin(vec![]);
        let out = p.register(SETUP, "s", &json!({ "slots": [4, 5] }));
        match &out[0] {
            MessageOut::SetSettings { context, payload } => {
                assert_eq!((context.as_str(), payload), ("s", &json!({ "loadout": [1, 2] })), "menu slots of an earlier build go")
            }
            other => panic!("expected SetSettings, got {other:?}"),
        }
        assert_eq!(p.keys["s"].loadout, [0, 1]);
        // 1-based, each once, 1 to 4 only; a saved choice is not saved again
        let out = p.register(SETUP, "t", &json!({ "loadout": [3, 1, 3, 0, 5, 4, 2] }));
        assert!(out.iter().all(|m| !matches!(m, MessageOut::SetSettings { .. })));
        assert_eq!(p.keys["t"].loadout, [2, 0, 3, 1]);
        // one is enough; none: the default
        p.register(SETUP, "u", &json!({ "loadout": [4] }));
        assert_eq!(p.keys["u"].loadout, [3]);
        p.register(SETUP, "v", &json!({ "loadout": [0, 7] }));
        assert_eq!(p.keys["v"].loadout, [0, 1]);
    }

    #[test]
    fn the_loadout_is_found_past_the_stratagems_the_game_gives() {
        let p = plugin_with(&MENU);
        assert_eq!((0..4).map(|k| p.loadout_slot(k)).collect::<Vec<_>>(), [Place::At(3), Place::At(4), Place::At(5), Place::At(6)]);
        // a mission starting with a stratagem of its own moves the loadout along by one
        let shifted = ["Reinforce", "SoS Beacon", "Resupply", "Call In Super Destroyer", "Orbital Laser", "LAS-98 Laser Cannon"];
        let p = plugin_with(&shifted);
        assert_eq!((p.loadout_slot(0), p.loadout_slot(1)), (Place::At(4), Place::At(5)));
        assert_eq!(p.loadout_slot(2), Place::Missing, "a loadout of two");
        // two of the mission's own before the loadout, and one handed out later after it: the loadout is found all the same
        let two = [
            "Reinforce",
            "SoS Beacon",
            "Resupply",
            "Call In Super Destroyer",
            "Orbital Illumination Flare",
            "Orbital Laser",
            "LAS-98 Laser Cannon",
            "LIFT-182 Warp Pack",
            "M-102 Gunner FRV",
            "NUX-223 Hellbomb",
        ];
        let p = plugin_with(&two);
        assert_eq!(
            (0..5).map(|k| p.loadout_slot(k)).collect::<Vec<_>>(),
            [Place::At(5), Place::At(6), Place::At(7), Place::At(8), Place::Missing]
        );
        // not read yet: before the menu, or a slot before it unread
        assert_eq!(plugin_with(&["Reinforce"]).loadout_slot(0), Place::Waiting);
        assert_eq!(plugin_with(&["Reinforce", "SoS Beacon", "", "Orbital Laser"]).loadout_slot(0), Place::Waiting);
        assert_eq!(plugin_with(&["Reinforce", "SoS Beacon", "Resupply", "Orbital Laser", ""]).loadout_slot(0), Place::At(3));
    }

    #[test]
    fn the_setup_key_binds_to_the_card_past_a_mission_stratagem_it_cannot_read() {
        // the live menu from issue #9: a mission put HMG Emplacement (one a player can also choose, so not flagged a
        // mission stratagem) and an Eagle the reader can't place ("") before the loadout, moving it to slots 6..10.
        // Counting the menu would take HMG for the first loadout stratagem and stall at the unreadable one; binding to
        // the card, which says what the player chose, finds the loadout all the same.
        let menu = [
            "Reinforce",
            "SoS Beacon",
            "Resupply",
            "E/MG-101 HMG Emplacement",
            "",
            "Eagle Rearm",
            "Orbital Laser",
            "LAS-98 Laser Cannon",
            "LIFT-182 Warp Pack",
            "EXO-45 Patriot Exosuit",
        ];
        let mut p = plugin_with(&menu);
        p.chosen = ["Orbital Laser", "LAS-98 Laser Cannon", "LIFT-182 Warp Pack", "EXO-45 Patriot Exosuit"]
            .iter()
            .map(|name| Some(p.catalog.iter().position(|s| s.name == *name).unwrap_or_else(|| panic!("no {name}"))))
            .collect();
        assert_eq!((0..4).map(|k| p.loadout_slot(k)).collect::<Vec<_>>(), [Place::At(6), Place::At(7), Place::At(8), Place::At(9)],);
        assert_eq!(p.loadout_slot(4), Place::Missing, "the loadout has four");
        // the first loadout stratagem not on screen yet: nothing is placed, even with the card known
        let mut early = plugin_with(&["Reinforce", "SoS Beacon", "Resupply"]);
        early.chosen = p.chosen.clone();
        assert_eq!(early.loadout_slot(0), Place::Waiting);
        // a card from an older loadout, none of it in the menu read in full: the menu is counted instead
        let mut stale = plugin_with(&["Reinforce", "SoS Beacon", "Resupply", "Orbital Gas Strike", "LIFT-182 Warp Pack"]);
        stale.chosen = p.chosen.clone();
        assert_eq!((0..3).map(|k| stale.loadout_slot(k)).collect::<Vec<_>>(), [Place::At(3), Place::At(4), Place::Missing]);
        // its first stratagem was brought again, in another place: the rest of the card doesn't follow it
        let again = ["Reinforce", "SoS Beacon", "Resupply", "Orbital Gas Strike", "Orbital Laser", "LIFT-182 Warp Pack"];
        let mut moved = plugin_with(&again);
        moved.chosen = p.chosen.clone();
        assert_eq!((0..3).map(|k| moved.loadout_slot(k)).collect::<Vec<_>>(), [Place::At(3), Place::At(4), Place::At(5)]);
        // brought last: the menu ends before the card does
        let mut last = plugin_with(&again[..5]);
        last.chosen = p.chosen.clone();
        assert_eq!((0..2).map(|k| last.loadout_slot(k)).collect::<Vec<_>>(), [Place::At(3), Place::At(4)]);
    }

    #[test]
    fn the_setup_key_keeps_to_the_card_past_a_gifted_stratagem() {
        // the menu from issue #43 at extraction: Orbital Confetti (handed out, but typed offensive) and SEAF Artillery
        // before the loadout. Counting would take Confetti for the first loadout stratagem, moving every key by one
        let menu = [
            "Reinforce",
            "Resupply",
            "Orbital Confetti",
            "SEAF Artillery",
            "Orbital 120mm HE Barrage",
            "Orbital Gas Strike",
            "DI-2 Shield Piercer",
            "LIFT-182 Warp Pack",
        ];
        let mut p = plugin_with(&menu);
        // no card (started mid-mission): counting skips Confetti, flagged as the game's in the catalog
        let at = [Place::At(4), Place::At(5), Place::At(6), Place::At(7)];
        assert_eq!((0..4).map(|k| p.loadout_slot(k)).collect::<Vec<_>>(), at);
        p.chosen = menu[4..]
            .iter()
            .map(|name| Some(p.catalog.iter().position(|s| s.name == *name).unwrap_or_else(|| panic!("no {name}"))))
            .collect();
        assert_eq!((0..4).map(|k| p.loadout_slot(k)).collect::<Vec<_>>(), at, "with the card");
        // an icon the card reader couldn't make out, whichever it is, moves none of them
        let whole = p.chosen.clone();
        for unread in 0..4 {
            p.chosen = whole.clone();
            p.chosen[unread] = None;
            assert_eq!((0..4).map(|k| p.loadout_slot(k)).collect::<Vec<_>>(), at, "without {}", menu[4 + unread]);
        }
        // a loadout of three, the last box empty: what the mission hands out after it is not the fourth
        let mut p =
            plugin_with(&["Reinforce", "Resupply", "Orbital Laser", "Orbital Gas Strike", "LIFT-182 Warp Pack", "NUX-223 Hellbomb"]);
        p.chosen = (2..5).map(|s| p.loadout[s].as_ref().map(|v| v.index)).chain([None]).collect();
        assert_eq!((2..4).map(|k| p.loadout_slot(k)).collect::<Vec<_>>(), [Place::At(4), Place::Missing]);
    }

    #[test]
    fn a_stratagem_setup_key_shows_its_stratagems_side_by_side_or_in_a_square() {
        let shifted = ["Reinforce", "SoS Beacon", "Resupply", "Call In Super Destroyer", "Orbital Laser", "LAS-98 Laser Cannon"];
        let mut p = plugin_with(&shifted);
        p.register(SETUP, "two", &json!({ "loadout": [1, 2] }));
        p.register(SETUP, "three", &json!({ "loadout": [2, 1, 3] }));
        let picture = |p: &mut Plugin, key: &str| {
            let out = p.paint(key);
            let png = B64.decode(image_of(&out[0]).strip_prefix("data:image/png;base64,").expect("a PNG")).unwrap();
            let (w, h, px) = decode(&png);
            assert_eq!((w, h), (144, 144), "{key}");
            move |x: usize, y: usize| -> [u8; 3] { std::array::from_fn(|c| px[(y * w + x) * 4 + c]) }
        };
        // two side by side across the middle: the Orbital Laser (red frame), then the Laser Cannon (blue frame)
        let at = picture(&mut p, "two");
        assert!(at(4, 72)[0] > 150 && at(4, 72)[2] < 120, "red: {:?}", at(4, 72));
        assert!(at(76, 72)[2] > 150 && at(76, 72)[0] < 120, "blue: {:?}", at(76, 72));
        // three in a square, two on top: the Laser Cannon, the Orbital Laser, and a third the loadout doesn't have
        let at = picture(&mut p, "three");
        assert!(at(4, 36)[2] > 150 && at(76, 36)[0] > 150, "{:?} {:?}", at(4, 36), at(76, 36));
        assert_eq!(at(72, 108), [0, 0, 0], "no third stratagem: black");
        // nothing read yet: the waiting signal in each place, as on the slot keys
        let mut p = plugin_with(&[]);
        p.register(SETUP, "two", &json!({ "loadout": [1, 2] }));
        let at = picture(&mut p, "two");
        assert_eq!((at(3, 39), at(75, 39)), ([90, 80, 47], [90, 80, 47]), "the signal's frame, gold at 45%");
        assert_eq!(at(74 + 34, 38 + 45), [255, 255, 238], "its dot");
        assert_eq!(p.setups.len(), 1, "cached");
        p.paint("two");
        assert_eq!(p.setups.len(), 1);
    }

    #[test]
    fn a_stratagem_setup_key_with_one_stratagem_shows_it_as_its_slot_key_does() {
        let mut p = plugin_with(&MENU);
        // the loadout's first stratagem, the Orbital Laser, which the menu has in its fourth slot
        p.register(SETUP, "one", &json!({ "loadout": [1] }));
        p.register(SLOT, "slot", &json!({ "slot": 4 }));
        let pixels = |p: &mut Plugin, key: &str| {
            let png = B64.decode(image_of(&p.paint(key)[0]).strip_prefix("data:image/png;base64,").expect("a PNG")).unwrap();
            decode(&png)
        };
        assert_eq!(pixels(&mut p, "one"), pixels(&mut p, "slot"), "ready: across the whole key");
        // cooling down: the fill and the seconds left, as on the slot key
        let laser = p.loadout[3].as_ref().expect("the Orbital Laser").index;
        let ready = Some(engine::ReadyAt { at: Instant::now() + Duration::from_millis(40_500), timed: true }); // mid-second: both paints show 40
        p.loadout[3] = Some(SlotView { ready, ..sv(laser, Status::Cooldown, 0.5, None) });
        assert_eq!(pixels(&mut p, "one"), pixels(&mut p, "slot"), "cooling down");
        // not read yet: the waiting signal across the whole key
        let mut p = plugin_with(&[]);
        p.register(SETUP, "one", &json!({ "loadout": [1] }));
        let (w, h, px) = pixels(&mut p, "one");
        let at = |x: usize, y: usize| -> [u8; 3] { std::array::from_fn(|c| px[(y * w + x) * 4 + c]) };
        assert_eq!((w, h), (144, 144));
        assert_eq!((at(3, 3), at(72, 96)), ([90, 80, 47], [255, 255, 238]), "the signal's frame, and its dot");
    }

    #[test]
    fn a_stratagem_setup_key_with_one_stratagem_throws_only_as_the_slot_keys_do() {
        assert!(!setup_throws(1, false), "the throw is left to the player");
        assert!(setup_throws(1, true), "with Throw after calling in");
        for picked in 2..=LOADOUT_SIZE {
            assert!(setup_throws(picked, false) && setup_throws(picked, true), "{picked}: each is thrown before the next");
        }
    }

    #[test]
    fn the_waiting_signal_is_drawn_like_the_slot_keys_one() {
        let img = acquiring_img(1, false, 144);
        let at = |x: usize, y: usize| -> [u8; 3] { std::array::from_fn(|c| img.px[(y * 144 + x) * 3 + c].round() as u8) };
        assert_eq!(at(2, 2), [90, 80, 47], "frame: #c9b269 at 45% on black");
        assert_eq!(at(30, 30), [38, 36, 26], "inside: #26241a");
        assert_eq!(at(72, 96), [255, 255, 238], "the dot");
        assert_eq!(at(72, 76), [255, 255, 238], "the first arc, lit at step 1");
        assert!(at(72, 60)[0] < 100, "the second arc, dim at step 1");
        assert_eq!(acquiring_img(1, true, 144).px[(96 * 144 + 72) * 3].round(), 154.0, "grey in standby: #9a9a9a");
    }

    #[test]
    fn off_the_mission_hud_a_slot_read_in_the_mission_shows_searching() {
        let mut p =
            plugin(vec![Some(sv(0, Status::Ready, 0.0, None)), Some(SlotView { prefilled: true, ..sv(0, Status::Unknown, 0.0, None) })]);
        p.state = GameState::Mission;
        assert_eq!(p.view(0).map(|v| v.status), Some(Status::Ready));
        p.state = GameState::Lobby;
        assert!(p.view(0).is_none() && p.is_acquiring(0));
        assert_eq!(p.view(1).map(|v| v.status), Some(Status::Unknown), "a slot from the loadout screen is shown as it is");
        assert_eq!(p.loadout[0].as_ref().map(|v| v.status), Some(Status::Ready), "what it holds is kept");
    }

    #[test]
    fn a_stratagem_on_its_way_shows_grey_until_its_cooldown_starts() {
        let mut p = plugin(vec![Some(sv(0, Status::Active, 0.3, None)), Some(sv(0, Status::Cooldown, 0.9, None))]);
        p.state = GameState::Mission;
        assert_eq!(p.view(0).map(|v| (v.status, v.fill)), Some((Status::Unavailable, 1.0)));
        assert_eq!(p.view(1).map(|v| v.status), Some(Status::Cooldown));
    }

    #[test]
    fn a_number_is_put_together_from_its_digits_centred() {
        let (w, h) = (124, 60);
        let cols = |n: u32| -> Vec<usize> {
            let ink = number_ink(n, w, h);
            (0..w).filter(|&x| (0..h).any(|y| ink[y * w + x] > 0.5)).collect()
        };
        for n in [7, 42, 215] {
            let c = cols(n);
            let (lo, hi) = (c[0], c[c.len() - 1]);
            assert!((lo as isize - (w - 1 - hi) as isize).abs() <= 4, "{n}: ink from {lo} to {hi} of {w}");
        }
        assert!(cols(42).len() > cols(7).len() && cols(215).len() > cols(42).len(), "more digits, more ink");
        assert_eq!(number_ink(88, w, h), number_ink(88, w, h));
    }

    #[test]
    fn a_cooling_key_counts_its_seconds_down_unless_turned_off() {
        let now = Instant::now();
        let cooling = |ms: u64, timed: bool| SlotView {
            ready: Some(engine::ReadyAt { at: now + Duration::from_millis(ms), timed }),
            ..sv(0, Status::Cooldown, 0.5, None)
        };
        let mut p = plugin(vec![]);
        assert_eq!(p.left(&cooling(44_600, true), now), Some((44, true)), "whole seconds, as the game's timer shows them");
        assert_eq!(p.left(&cooling(44_600, false), now), Some((44, false)), "an estimate from the fill");
        assert_eq!(p.left(&cooling(900, true), now), None, "under a second: nothing to count");
        let just_under = SlotView {
            ready: Some(engine::ReadyAt { at: now + Duration::from_secs(40) - Duration::from_micros(1), timed: true }),
            ..sv(0, Status::Cooldown, 0.5, None)
        };
        assert_eq!(p.left(&just_under, now), Some((39, true)), "never rounded up to the next second");
        assert_eq!(p.left(&sv(0, Status::Ready, 0.0, None), now), None);
        p.seconds = false;
        assert_eq!(p.left(&cooling(44_600, true), now), None);
    }

    #[test]
    fn the_seconds_left_are_drawn_in_the_middle_of_the_icon() {
        let v = sv(0, Status::Cooldown, 0.5, None);
        let (w, h, plain) = decode(&icon_png(&icon(), &v, None).expect("drawn"));
        let (_, _, counted) = decode(&icon_png(&icon(), &v, Some((45, true))).expect("drawn"));
        let row = |px: &[u8], y: usize| -> f32 { (0..w).map(|x| px[(y * w + x) * 4] as f32).sum::<f32>() / w as f32 };
        assert_eq!(row(&counted, 2), row(&plain, 2), "the top is left alone");
        let cream = (0..w).filter(|&x| counted[(h / 2 * w + x) * 4] as f32 == CREAM[0]).count();
        assert!(cream > w / 10, "cream digits across the middle row: {cream} pixels");
    }

    #[test]
    fn a_press_goes_through_unless_the_stratagem_is_busy() {
        let now = Instant::now();
        let v = |status: Status| SlotView { index: 0, status, fill: 0.5, badge: None, ready: None, code: None, prefilled: false };
        assert!(callable(&v(Status::Ready), now) && callable(&v(Status::Unknown), now));
        for status in [Status::Cooldown, Status::Unavailable, Status::Active] {
            assert!(!callable(&v(status), now), "{status:?}");
        }
        let ending = SlotView { ready: Some(engine::ReadyAt { at: now + Duration::from_millis(200), timed: true }), ..v(Status::Cooldown) };
        assert!(callable(&ending, now), "the last moment of a cooldown read on screen");
        let guessed = SlotView { prefilled: true, ..v(Status::Unavailable) };
        assert!(callable(&guessed, now), "only the loadout screen said unavailable");
    }

    #[test]
    fn a_new_slot_key_takes_the_first_free_slot_and_saves_it() {
        let mut p = plugin(vec![]);
        let out = p.register(SLOT, "a", &json!({}));
        match &out[0] {
            MessageOut::SetSettings { context, payload } => assert_eq!((context.as_str(), &payload["slot"]), ("a", &json!(1))),
            other => panic!("expected SetSettings, got {other:?}"),
        }
        assert_eq!(out.len(), 3, "settings, image, title");
        let out = p.register(SLOT, "b", &json!({ "show_name": true }));
        match &out[0] {
            MessageOut::SetSettings { payload, .. } => assert_eq!(payload, &json!({ "show_name": true, "slot": 2 })),
            other => panic!("expected SetSettings, got {other:?}"),
        }
        let out = p.register(SLOT, "c", &json!({ "slot": 7 }));
        assert_eq!(out.len(), 2, "a saved slot is not saved again");
        assert_eq!((p.keys["a"].slot, p.keys["b"].slot, p.keys["c"].slot), (0, 1, 6));
        assert!(p.keys["b"].show_name && !p.keys["a"].show_name);
        // slot 0 in the settings means none; a key re-registering skips its own slot when looking
        p.register(SLOT, "d", &json!({ "slot": 0 }));
        assert_eq!(p.keys["d"].slot, 2);
        p.register(SLOT, "a", &json!({}));
        assert_eq!(p.keys["a"].slot, 0);
        // other actions do not take slots
        assert!(p.register(SCAN, "s", &json!({})).iter().all(|m| !matches!(m, MessageOut::SetSettings { .. })));
    }

    #[test]
    fn slot_keys_paint_the_icon_or_a_placeholder() {
        let mut p = plugin(vec![Some(sv(0, Status::Ready, 0.0, None)), None, None, None, Some(sv(0, Status::Cooldown, 0.5, None))]);
        p.register(SLOT, "named", &json!({ "slot": 1, "show_name": true }));
        p.register(SLOT, "plain", &json!({ "slot": 5 }));
        p.register(SLOT, "gap", &json!({ "slot": 2 }));
        p.register(SLOT, "past", &json!({ "slot": 9 }));
        let out = p.paint("named");
        assert!(image_of(&out[0]).starts_with("data:image/png;base64,"));
        assert_eq!(title_of(&out[1]), "Reinforce");
        let out = p.paint("plain");
        assert!(image_of(&out[0]).starts_with("data:image/png;base64,"));
        assert_eq!(title_of(&out[1]), "");
        assert_eq!(image_of(&p.paint("gap")[0]), acquiring(0, false));
        assert_eq!(image_of(&p.paint("past")[0]), blank());
        assert_eq!(p.icons.len(), 2, "one cached icon per (stratagem, status, fill step, badge)");
        assert!(p.paint("unknown context").is_empty());
    }

    #[test]
    fn scan_and_clear_keys_follow_the_game_state() {
        let mut p = plugin(vec![]);
        p.register(SCAN, "scan", &json!({}));
        p.register(CLEAR, "clear", &json!({}));
        p.frame = 5;
        assert_eq!(image_of(&p.paint("scan")[0]), radar(0, "#8a8a8a"), "game missing: grey, at rest");
        p.state = GameState::Lobby;
        assert_eq!(image_of(&p.paint("scan")[0]), radar(150, "#ffd23f"));
        p.state = GameState::Mission;
        assert_eq!(image_of(&p.paint("scan")[0]), radar(150, "#7be07b"));
        assert_eq!(image_of(&p.paint("clear")[0]), clear_icon(false));
        p.standby = true;
        assert_eq!(image_of(&p.paint("scan")[0]), start_icon());
        assert_eq!(image_of(&p.paint("clear")[0]), clear_icon(true));
    }

    /// Not a check: plays a scripted mission through the plugin's own painting code and writes every frame's
    /// key images to `target/demo/frames.json`, which `tools/make_demo_gif.py` turns into `docs/img/demo.gif`.
    /// cargo test --bin hd2-plugin -- --ignored --nocapture demo_frames
    #[test]
    #[ignore = "generator for docs/img/demo.gif"]
    fn demo_frames() {
        use hd_scanner::matcher::column_box;

        let data = Data::Embedded;
        let mut m = Matcher::load(&data).expect("catalog");
        let catalog = catalog(&m);
        let idx = |name: &str| catalog.iter().position(|s| s.name == name).unwrap_or_else(|| panic!("no {name}"));
        let (reinforce, sos, resupply) = (idx("Reinforce"), idx("SoS Beacon"), idx("Resupply"));
        let (laser, quasar, warp, frv) =
            (idx("Orbital Laser"), idx("LAS-99 Quasar Cannon"), idx("LIFT-182 Warp Pack"), idx("M-102 Gunner FRV"));

        // the game's own count badges, as read from the screenshot fixtures
        let mut badges = |fixture: &str| -> HashMap<usize, Badge> {
            let col = Img::load_png(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(fixture)).expect("fixture");
            let (x0, y0, _, _) = column_box(2560, 1440, 1.0);
            m.reset();
            m.read_rows(&col, 1440, (x0, y0), 1.0).into_iter().filter_map(|r| r.badge.map(|b| (r.index, b))).collect()
        };
        let (open, activating) = (badges("menu_open.png"), badges("menu_activating.png"));
        let laser_uses = |left: u8| if left == 3 { activating.get(&laser).cloned() } else { open.get(&laser).cloned() };

        let keys = ["scan", "clear", "s1", "s2", "s3", "s4", "s5", "s6", "s7", "setup"];
        let mut p = Plugin {
            keys: HashMap::new(),
            loadout: vec![],
            chosen: Vec::new(),
            catalog,
            icons: HashMap::new(),
            setups: HashMap::new(),
            frame: 0,
            state: GameState::Missing,
            standby: true,
            seconds: true,
            flashes: HashMap::new(),
            cooling: Vec::new(),
        };
        p.register(SCAN, "scan", &json!({}));
        p.register(CLEAR, "clear", &json!({}));
        for k in 1..=7 {
            p.register(SLOT, &format!("s{k}"), &json!({ "slot": k }));
        }
        // the loadout's second and third stratagems: the Quasar Cannon and the Warp Pack
        p.register(SETUP, "setup", &json!({ "loadout": [2, 3] }));
        let mut frames: Vec<Value> = Vec::new();
        // the flashes playing, as (key, which, the frame it started at): a flash runs on the clock, and the frames
        // here are drawn all at once, so each is set to the age it has at its frame
        let mut flashing: Vec<(&str, Flash, usize)> = Vec::new();
        let shot = std::cell::Cell::new(0usize); // frames drawn so far
        let mut shoot = |p: &mut Plugin, pressed: Option<usize>, flashing: &[(&str, Flash, usize)]| {
            p.frame += 1;
            p.flashes.clear();
            for &(key, flash, start) in flashing {
                let age = ANIM * (frames.len() - start) as u32;
                if age < FLASH_FOR {
                    p.flashes.insert(key.into(), (flash, Instant::now() - age));
                }
            }
            let images: Vec<String> = keys.iter().map(|k| image_of(&p.paint(k)[0]).to_string()).collect();
            frames.push(json!({ "keys": images, "pressed": pressed }));
            shot.set(frames.len());
        };

        // the game is closed: a start button, grey keys; then the start button is pressed
        for i in 0..8 {
            shoot(&mut p, (i == 7).then_some(0), &flashing);
        }
        // the game runs, on the ship: yellow radar, the slots wait for a loadout
        (p.standby, p.state) = (false, GameState::Lobby);
        for _ in 0..12 {
            shoot(&mut p, None, &flashing);
        }
        // a mission starts: green radar; the menu is read once and the keys fill
        p.state = GameState::Mission;
        for _ in 0..4 {
            shoot(&mut p, None, &flashing);
        }
        let ready = |index: usize, badge: Option<Badge>| Some(sv(index, Status::Ready, 0.0, badge));
        let mut loadout = vec![
            ready(reinforce, open.get(&reinforce).cloned()),
            ready(sos, open.get(&sos).cloned()),
            ready(resupply, None),
            ready(laser, laser_uses(3)),
            ready(quasar, None),
            ready(warp, None),
            ready(frv, None),
        ];
        p.loadout = loadout.clone();
        for _ in 0..8 {
            shoot(&mut p, None, &flashing);
        }
        // the Orbital Laser is called in from its key, then the Setup key calls the Quasar Cannon and, a throw later,
        // the Warp Pack: each grey while on its way, then cooling down (fill from the bottom and seconds left, sped
        // up here: a frame counts for two seconds). A press on the cooling laser is refused.
        let flight = |t: i32, start: i32, flying: i32, cooling: i32| -> Option<(Status, f32, i32)> {
            let t = t - start;
            if t < 0 {
                None
            } else if t < flying {
                Some((Status::Active, (t + 1) as f32 / (flying + 1) as f32, 0))
            } else if t < flying + cooling {
                Some((Status::Cooldown, 1.0 - (t - flying) as f32 / cooling as f32, flying + cooling - t))
            } else {
                None
            }
        };
        let slot = |index: usize, state: Option<(Status, f32, i32)>, badge: Option<Badge>| match state {
            None => sv(index, Status::Ready, 0.0, badge),
            Some((Status::Cooldown, fill, left)) => SlotView {
                ready: Some(engine::ReadyAt { at: Instant::now() + Duration::from_millis(left as u64 * 2000 + 500), timed: true }),
                ..sv(index, Status::Cooldown, fill, badge)
            },
            Some((status, fill, _)) => sv(index, status, fill, badge),
        };
        for t in 0..56 {
            let (l, q, w) = (flight(t, 0, 8, 24), flight(t, 10, 6, 28), flight(t, 15, 6, 30));
            loadout[3] = Some(slot(laser, l, laser_uses(if t >= 8 { 2 } else { 3 })));
            loadout[4] = Some(slot(quasar, q, None));
            loadout[5] = Some(slot(warp, w, None));
            p.loadout = loadout.clone();
            // (the key pressed, the flash it plays), then the keys whose cooldown ends at this frame
            let pressed = match t {
                0 => Some((5, "s4", Flash::Launch)),
                10 => Some((9, "setup", Flash::Launch)),
                20 => Some((5, "s4", Flash::Denied)),
                _ => None,
            };
            let now = shot.get();
            flashing.extend(pressed.map(|(_, key, flash)| (key, flash, now)));
            flashing
                .extend([(32, "s4"), (44, "s5"), (51, "s6")].iter().filter(|(at, _)| *at == t).map(|&(_, key)| (key, Flash::Ready, now)));
            shoot(&mut p, pressed.map(|(k, _, _)| k), &flashing);
        }
        for _ in 0..8 {
            shoot(&mut p, None, &flashing);
        }

        let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/demo");
        std::fs::create_dir_all(&out).expect("target/demo");
        let file = out.join("frames.json");
        std::fs::write(&file, serde_json::to_vec(&json!({ "columns": 5, "frame_ms": ANIM.as_millis() as u64, "frames": frames })).unwrap())
            .expect("write frames");
        println!("{} frames written to {}", frames.len(), file.display());
    }

    /// Not a check: the keys the plugin draws for two real screenshots of the menu (read through the reader,
    /// each row shown as a key shows it on first sight), the keys in standby, and the Scan key's four looks.
    /// `tools/make_store_media.py` lays them out next to the screenshots for the Marketplace page.
    /// cargo test --bin hd2-plugin -- --ignored --nocapture store_scenes
    #[test]
    #[ignore = "generator for the Marketplace media"]
    fn store_scenes() {
        use hd_scanner::matcher::column_box;

        let data = Data::Embedded;
        let mut m = Matcher::load(&data).expect("catalog");
        let catalog = catalog(&m);
        let keys = ["scan", "clear", "s1", "s2", "s3", "s4", "s5", "s6", "s7", "setup"];
        let mut p = Plugin {
            keys: HashMap::new(),
            loadout: vec![],
            chosen: Vec::new(),
            catalog,
            icons: HashMap::new(),
            setups: HashMap::new(),
            frame: 4,
            state: GameState::Mission,
            standby: false,
            seconds: true,
            flashes: HashMap::new(),
            cooling: Vec::new(),
        };
        p.register(SCAN, "scan", &json!({}));
        p.register(CLEAR, "clear", &json!({}));
        for k in 1..=7 {
            p.register(SLOT, &format!("s{k}"), &json!({ "slot": k }));
        }
        // the loadout's second and third stratagems: the Quasar Cannon and the Warp Pack
        p.register(SETUP, "setup", &json!({ "loadout": [2, 3] }));
        let shoot = |p: &mut Plugin| -> Vec<String> { keys.iter().map(|k| image_of(&p.paint(k)[0]).to_string()).collect() };

        let mut scenes = serde_json::Map::new();
        for fixture in ["menu_open", "menu_unavailable"] {
            let col = Img::load_png(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(format!("{fixture}.png")))
                .expect("fixture");
            let (x0, y0, _, _) = column_box(2560, 1440, 1.0);
            m.reset();
            let rows = m.read_rows(&col, 1440, (x0, y0), 1.0);
            let mut loadout: Loadout = vec![None; rows.iter().map(|r| r.slot + 1).max().unwrap_or(0)];
            for r in rows {
                let (status, fill) = match r.status {
                    Status::Cooldown => (Status::Cooldown, r.fill_bottom),
                    Status::Active => (Status::Active, r.fill_top),
                    Status::Unavailable => (Status::Unavailable, 1.0),
                    _ => (Status::Ready, 0.0),
                };
                let badge = if status == Status::Unavailable { None } else { r.badge };
                loadout[r.slot] = Some(SlotView { index: r.index, status, fill, badge, ready: None, code: None, prefilled: false });
            }
            p.loadout = loadout;
            scenes.insert(fixture.into(), json!(shoot(&mut p)));
        }
        (p.loadout, p.standby, p.state) = (vec![], true, GameState::Missing);
        scenes.insert("standby".into(), json!(shoot(&mut p)));

        // a press of the Setup key: both ready, the Quasar Cannon on its way, then the Warp Pack on its way too
        let idx = |name: &str| p.catalog.iter().position(|s| s.name == name).unwrap_or_else(|| panic!("no {name}"));
        let (quasar, warp) = (idx("LAS-99 Quasar Cannon"), idx("LIFT-182 Warp Pack"));
        let menu: Vec<usize> =
            ["Reinforce", "SoS Beacon", "Resupply", "Orbital Laser", "LAS-99 Quasar Cannon", "LIFT-182 Warp Pack", "M-102 Gunner FRV"]
                .iter()
                .map(|n| idx(n))
                .collect();
        (p.standby, p.state) = (false, GameState::Mission);
        let mut setup = serde_json::Map::new();
        for (name, q, w) in [
            ("ready", (Status::Ready, 0.0), (Status::Ready, 0.0)),
            ("first", (Status::Active, 0.5), (Status::Ready, 0.0)),
            ("both", (Status::Active, 0.9), (Status::Active, 0.4)),
        ] {
            p.loadout = menu
                .iter()
                .map(|&i| {
                    let (status, fill) = if i == quasar {
                        q
                    } else if i == warp {
                        w
                    } else {
                        (Status::Ready, 0.0)
                    };
                    Some(sv(i, status, fill, None))
                })
                .collect();
            setup.insert(name.into(), json!(image_of(&p.paint("setup")[0])));
        }
        p.loadout = vec![];

        let mut scan = serde_json::Map::new();
        for (name, standby, state) in [
            ("start", true, GameState::Missing),
            ("missing", false, GameState::Missing),
            ("lobby", false, GameState::Lobby),
            ("mission", false, GameState::Mission),
        ] {
            (p.standby, p.state) = (standby, state);
            scan.insert(name.into(), json!(image_of(&p.paint("scan")[0])));
        }

        let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/demo");
        std::fs::create_dir_all(&out).expect("target/demo");
        let file = out.join("scenes.json");
        std::fs::write(&file, serde_json::to_vec(&json!({ "columns": 5, "scenes": scenes, "scan": scan, "setup": setup })).unwrap())
            .expect("write scenes");
        println!("scenes written to {}", file.display());
    }
}
