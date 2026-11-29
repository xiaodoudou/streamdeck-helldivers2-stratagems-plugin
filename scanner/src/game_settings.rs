//! The HUD settings the game saves in %APPDATA%\Arrowhead\Helldivers2\saves\<account>_user_settings.config, a
//! `key = value` text file written as soon as a setting changes.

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

/// The settings file last written, with when: one per account that played on this PC.
pub fn latest(dir: &Path) -> Option<(PathBuf, SystemTime)> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with("_user_settings.config"))
        .filter_map(|e| Some((e.path(), e.metadata().ok()?.modified().ok()?)))
        .max_by_key(|(_, t)| *t)
}

pub fn saves_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join("Arrowhead").join("Helldivers2").join("saves"))
}

/// Re-reads the settings file only when it changed.
#[derive(Default)]
pub struct Watcher {
    seen: Option<(PathBuf, SystemTime)>,
    pub hud: Option<GameHud>,
}

impl Watcher {
    /// Returns whether the HUD settings changed.
    pub fn poll(&mut self) -> bool {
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
