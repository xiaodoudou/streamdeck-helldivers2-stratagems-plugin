//! The settings the game saves, in text files written as soon as a setting changes. In %APPDATA%\Arrowhead\
//! Helldivers2: the HUD's in saves\<account>_user_settings.config, the resolution in user_settings.config. The key
//! bindings are in input_settings.config, in Steam's userdata folder of the game (its cloud saves), or in saves\
//! without them; https://content.thehelldiversgame.com/help/inputs.md describes that file.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GameHud {
    pub scale: f64, // the game's HUD scale (0.75 to 1.25); see curve::GAME_SCALE_AT_ONE
    pub curve: f64, // 0 (flat) to 1
}

/// The HUD settings in a settings file's text; None when either is missing.
pub fn parse(text: &str) -> Option<GameHud> {
    let value = |key: &str| {
        text.lines().find_map(|l| {
            let (k, v) = l.split_once('=')?;
            (k.trim() == key).then(|| v.trim().parse::<f64>().ok()).flatten()
        })
    };
    let (scale, curve) = (value("hud_scale")?, value("hud_curve")?);
    (scale.is_finite() && curve.is_finite()).then_some(GameHud { scale, curve: curve.clamp(0.0, 1.0) })
}

/// The resolution in user_settings.config's text, written as `screen_resolution = [` and a number on each of the
/// next two lines; None when missing or not a size.
pub fn parse_size(text: &str) -> Option<(usize, usize)> {
    let list = text.split_once("screen_resolution")?.1.split_once('[')?.1.split_once(']')?.0;
    let mut n = list.split_whitespace().map(|v| v.trim_matches(',').parse::<usize>().ok());
    let (w, h) = (n.next()??, n.next()??);
    (w >= 640 && h >= 360).then_some((w, h))
}

/// The key bindings the plugin types with, as the game has them: None for one bound to nothing the plugin can
/// press (no keyboard or mouse binding, or a key it has no name for).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GameKeys {
    pub menu_key: Option<String>,
    pub menu_mode: Option<String>, // "hold" or "toggle"
    pub up: Option<String>,
    pub down: Option<String>,
    pub left: Option<String>,
    pub right: Option<String>,
    pub throw_key: Option<String>, // the game's Fire
}

/// The plugin's name (see input.rs) for a key or mouse button as the game writes it: "left ctrl", "MouseButtonLeft".
pub fn key_name(input: &str) -> Option<String> {
    let s: String = input.to_lowercase().chars().filter(|c| !c.is_whitespace()).collect();
    let name = match s.as_str() {
        "mousebuttonleft" => "mouse1".to_string(),
        "mousebuttonright" => "mouse2".to_string(),
        "mousebuttonmiddle" => "mouse3".to_string(),
        "mousebutton4" => "mouse4".to_string(),
        "mousebutton5" => "mouse5".to_string(),
        "esc" => "escape".to_string(),
        "return" => "enter".to_string(),
        // "left ctrl" is lctrl; "left" alone is the arrow
        _ => match (s.strip_prefix("left"), s.strip_prefix("right")) {
            (Some(k), _) if !k.is_empty() => format!("l{k}"),
            (_, Some(k)) if !k.is_empty() => format!("r{k}"),
            _ => s.clone(),
        },
    };
    crate::input::valid(&name).then_some(name)
}

/// What is between the brackets of `name = <open> ... <close>` in `text`, inner brackets matched.
fn block<'a>(text: &'a str, name: &str, open: char, close: char) -> Option<&'a str> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut from = 0;
    while let Some(at) = text[from..].find(name).map(|i| i + from) {
        from = at + name.len();
        let rest = text[from..].trim_start();
        let whole = !text[..at].chars().next_back().is_some_and(word);
        let Some(rest) = rest.strip_prefix('=').map(str::trim_start).filter(|_| whole) else { continue };
        let Some(body) = rest.strip_prefix(open) else { continue };
        let mut depth = 1;
        for (i, c) in body.char_indices() {
            depth += (c == open) as i32 - (c == close) as i32;
            if depth == 0 {
                return Some(&body[..i]);
            }
        }
        return None;
    }
    None
}

/// The value of `key = "value"` in one binding.
fn field<'a>(binding: &'a str, key: &str) -> Option<&'a str> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut from = 0;
    while let Some(at) = binding[from..].find(key).map(|i| i + from) {
        from = at + key.len();
        let whole = !binding[..at].chars().next_back().is_some_and(word);
        let rest = binding[from..].trim_start();
        if let Some(v) = rest.strip_prefix('=').map(str::trim_start).and_then(|r| r.strip_prefix('"')).filter(|_| whole) {
            return v.split_once('"').map(|(v, _)| v);
        }
    }
    None
}

/// The key bindings in input_settings.config's text. The file only holds what was changed, an action listed there
/// replacing all its default bindings: an action it doesn't list has the game's default.
pub fn parse_keys(text: &str) -> GameKeys {
    // (key or button, trigger) of the action's first keyboard or mouse binding
    let bound = |group: &str, action: &str, default: (&str, &str)| -> Option<(String, String)> {
        let Some(list) = block(text, group, '{', '}').and_then(|g| block(g, action, '[', ']')) else {
            return Some((default.0.to_string(), default.1.to_string()));
        };
        list.split('{').skip(1).find_map(|b| {
            let device = field(b, "device_type")?;
            (device == "Keyboard" || device == "Mouse").then(|| Some((field(b, "input")?.to_string(), field(b, "trigger")?.to_string())))?
        })
    };
    let key = |action: &str, default: &str| bound("Stratagem", action, (default, "Press")).and_then(|(k, _)| key_name(&k));
    let start = bound("Stratagem", "Start", ("left ctrl", "Hold"));
    GameKeys {
        menu_key: start.as_ref().and_then(|(k, _)| key_name(k)),
        // held while the code is entered, or tapped to open the menu
        menu_mode: start.map(|(_, trigger)| if trigger == "Hold" { "hold" } else { "toggle" }.to_string()),
        up: key("Up", "w"),
        down: key("Down", "s"),
        left: key("Left", "a"),
        right: key("Right", "d"),
        throw_key: bound("Avatar", "Fire", ("MouseButtonLeft", "Hold")).and_then(|(k, _)| key_name(&k)),
    }
}

/// Where Steam is installed, from the registry.
fn steam_dir() -> Option<PathBuf> {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    use windows::core::w;
    let mut buf = [0u16; 520];
    let mut size = (buf.len() * 2) as u32;
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Valve\\Steam"),
            w!("SteamPath"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    read.is_ok().then(|| PathBuf::from(String::from_utf16_lossy(&buf[..len])))
}

/// The key bindings file last written, with when: one per account, in Steam's cloud saves of the game or, without
/// them, beside the HUD settings.
pub fn keys_file() -> Option<(PathBuf, SystemTime)> {
    const GAME: &str = "553850"; // the game's Steam id
    let written = |p: PathBuf| Some((p.metadata().ok()?.modified().ok()?, p));
    let accounts = steam_dir().and_then(|s| std::fs::read_dir(s.join("userdata")).ok()).into_iter().flatten().filter_map(Result::ok);
    let cloud = accounts.flat_map(|a| {
        let game = a.path().join(GAME);
        [game.join("remote").join("input_settings.config"), game.join("input_settings.config")]
    });
    let local = saves_dir().and_then(|d| std::fs::read_dir(d).ok()).into_iter().flatten().filter_map(Result::ok);
    let local = local.filter(|e| e.file_name().to_string_lossy().ends_with("_input_settings.config")).map(|e| e.path());
    cloud.chain(local).filter_map(written).max_by_key(|(t, _)| *t).map(|(t, p)| (p, t))
}

/// The settings file last written, with when: one per account that played on this PC.
pub fn latest(dir: &Path) -> Option<(PathBuf, SystemTime)> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with("_user_settings.config"))
        .filter_map(|e| Some((e.path(), e.metadata().ok()?.modified().ok()?)))
        .max_by_key(|(_, t)| *t)
}

pub fn game_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join("Arrowhead").join("Helldivers2"))
}

pub fn saves_dir() -> Option<PathBuf> {
    Some(game_dir()?.join("saves"))
}

/// Re-reads the settings files only when they changed.
#[derive(Default)]
pub struct Watcher {
    seen: Option<(PathBuf, SystemTime)>,
    seen_size: Option<SystemTime>,
    seen_keys: Option<Option<(PathBuf, SystemTime)>>, // None: not looked for yet
    pub hud: Option<GameHud>,
    pub size: Option<(usize, usize)>, // the game's resolution
    pub keys: Option<GameKeys>,       // None when the game has never run here: its defaults can't be assumed
}

impl Watcher {
    /// Returns whether the HUD settings changed.
    pub fn poll(&mut self) -> bool {
        let file = game_dir().map(|d| d.join("user_settings.config"));
        let written = file.as_ref().and_then(|f| f.metadata().ok()?.modified().ok());
        if written != self.seen_size {
            self.seen_size = written;
            self.size = file.and_then(|f| std::fs::read_to_string(f).ok()).and_then(|t| parse_size(&t));
        }
        let keys = keys_file();
        if self.seen_keys.as_ref() != Some(&keys) {
            // no bindings file where the game has run: nothing was changed, so all are the defaults
            let played = game_dir().is_some_and(|d| d.is_dir());
            self.keys = match &keys {
                Some((p, _)) => std::fs::read_to_string(p).ok().map(|t| parse_keys(&t)),
                None => played.then(|| parse_keys("")),
            };
            self.seen_keys = Some(keys);
        }
        let latest = saves_dir().and_then(|d| latest(&d));
        if latest == self.seen {
            return false;
        }
        let hud = latest.as_ref().and_then(|(p, _)| std::fs::read_to_string(p).ok()).and_then(|t| parse(&t));
        self.seen = latest;
        let changed = hud != self.hud;
        self.hud = hud;
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_hud_settings_as_the_game_writes_them() {
        let text = "\ncrossplay_enabled = true\nhud_curve = 0.69999998807907104\nhud_offset = 0\nhud_scale = 0.75\nlanguage = \"us\"\n";
        let hud = parse(text).unwrap();
        assert!((hud.curve - 0.7).abs() < 1e-6 && hud.scale == 0.75);
    }

    #[test]
    fn a_missing_or_broken_value_reads_nothing() {
        assert_eq!(parse("hud_scale = 1\n"), None);
        assert_eq!(parse("hud_scale = x\nhud_curve = 0\n"), None);
        assert_eq!(parse("hud_scale_x = 1\nhud_curve = 0\n"), None, "keys are matched whole");
    }

    #[test]
    fn reads_the_resolution_as_the_game_writes_it() {
        assert_eq!(parse_size("vsync = false\nscreen_resolution = [\n\t2560\n\t1440\n]\nfullscreen_output = 0\n"), Some((2560, 1440)));
        assert_eq!(parse_size("screen_resolution = [\n]\n"), None);
        assert_eq!(parse_size("screen_resolution = [\n\t0\n\t0\n]\n"), None);
        assert_eq!(parse_size("vsync = false\n"), None);
    }

    #[test]
    fn keys_are_named_as_the_plugin_names_them() {
        for (game, ours) in [
            ("left ctrl", Some("lctrl")),
            ("right shift", Some("rshift")),
            ("left alt", Some("lalt")),
            ("left", Some("left")),
            ("up", Some("up")),
            ("q", Some("q")),
            ("space", Some("space")),
            ("page down", Some("pagedown")),
            ("MouseButtonLeft", Some("mouse1")),
            ("MouseButton4", Some("mouse4")),
            ("XboxLeftShoulder", None),
            ("", None),
        ] {
            assert_eq!(key_name(game).as_deref(), ours, "{game:?}");
        }
    }

    #[test]
    fn reads_the_key_bindings_as_the_game_writes_them() {
        let entry = |device: &str, input: &str, trigger: &str| {
            format!(
                "\t\t{{\n\t\t\ttrigger = \"{trigger}\"\n\t\t\tdevice_type = \"{device}\"\n\t\t\tinput = \"{input}\"\n\t\t\tthreshold = 0.25\n\t\t}}\n"
            )
        };
        let action = |name: &str, pad: &str, key: &str, trigger: &str| {
            format!("\t{name} = [\n{}{}\t]\n", entry("PadDS", pad, "Press"), entry("Keyboard", key, trigger))
        };
        // a file as the game saved it: the menu key tapped, the arrows for the code, Fire left as it was
        let text = format!(
            "// a comment\nAvatar = {{\n{}}}\nStratagem = {{\n{}{}{}{}{}}}\n",
            action("Climb", "Cross", "space", "Press"),
            action("Up", "DUp", "up", "Press"),
            action("Start", "R1", "left ctrl", "Tap"),
            action("Left", "DLeft", "left", "Press"),
            action("Down", "DDown", "down", "Press"),
            action("Right", "DRight", "right", "Press"),
        );
        let k = parse_keys(&text);
        let some = |s: &str| Some(s.to_string());
        assert_eq!((k.menu_key, k.menu_mode), (some("lctrl"), some("toggle")));
        assert_eq!((k.up, k.down, k.left, k.right), (some("up"), some("down"), some("left"), some("right")));
        assert_eq!(k.throw_key, some("mouse1"), "not in the file: the game's default");
        // nothing changed: all defaults
        let d = parse_keys("settings = {\n\tmouse_acceleration = 0\n}\n");
        assert_eq!((d.menu_key, d.menu_mode), (some("lctrl"), some("hold")));
        assert_eq!((d.up, d.down, d.left, d.right, d.throw_key), (some("w"), some("s"), some("a"), some("d"), some("mouse1")));
        // an action with no keyboard binding left, and one on a key the plugin can't press
        let odd = format!(
            "Stratagem = {{\n\tUp = [\n{}\t]\n{}}}\n",
            entry("PadDS", "DUp", "Press"),
            action("Down", "DDown", "numpad 2", "Press")
        );
        let o = parse_keys(&odd);
        assert_eq!((o.up, o.down, o.left), (None, None, some("a")));
    }

    #[test]
    fn the_latest_settings_file_wins() {
        let dir = std::env::temp_dir().join(format!("hd2-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (old, new) = (dir.join("a_user_settings.config"), dir.join("b_user_settings.config"));
        std::fs::write(&old, "hud_scale = 1\nhud_curve = 0\n").unwrap();
        std::fs::write(dir.join("b_user_settings.config.old"), "").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&new, "hud_scale = 1\nhud_curve = 0\n").unwrap();
        assert_eq!(latest(&dir).map(|(p, _)| p), Some(new));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
