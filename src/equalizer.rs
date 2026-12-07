use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub const BANDS: [(f32, &str); 5] = [
    (60.0, "60 Hz"),
    (250.0, "250 Hz"),
    (1_000.0, "1 kHz"),
    (4_000.0, "4 kHz"),
    (12_000.0, "12 kHz"),
];
pub const MAX_GAIN: i8 = 12;
pub type Gains = [i8; BANDS.len()];

const BUILT_IN: [(&str, Gains); 6] = [
    ("Flat", [0, 0, 0, 0, 0]),
    ("Bass Boost", [6, 3, 0, 0, 0]),
    ("Vocal Clarity", [-3, -2, 3, 4, 1]),
    ("Rock", [4, 1, -2, 3, 4]),
    ("Jazz", [3, 1, 0, 2, 3]),
    ("Treble Boost", [0, 0, 0, 3, 6]),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Preset {
    name: String,
    gains: Gains,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    pub gains: Gains,
    custom: Vec<Preset>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            gains: [0; BANDS.len()],
            custom: Vec::new(),
        }
    }
}

impl Settings {
    fn path() -> Option<PathBuf> {
        dirs::config_dir().map(|dir| dir.join("stash/equalizer.json"))
    }

    pub fn load() -> Self {
        Self::path()
            .and_then(|path| Self::read(&path).ok())
            .unwrap_or_default()
    }

    fn read(path: &Path) -> anyhow::Result<Self> {
        let mut settings: Self = serde_json::from_slice(&fs::read(path)?)?;
        settings.gains = sanitize(settings.gains);
        for preset in &mut settings.custom {
            preset.gains = sanitize(preset.gains);
        }
        Ok(settings)
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let path = Self::path().ok_or_else(|| anyhow::anyhow!("No configuration directory"))?;
        self.write(&path)
    }

    fn write(&self, path: &Path) -> anyhow::Result<()> {
        let dir = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("No configuration directory"))?;
        fs::create_dir_all(dir)?;
        let file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer_pretty(file.as_file(), self)?;
        file.persist(path)?;
        Ok(())
    }

    pub fn presets(&self) -> impl Iterator<Item = (&str, Gains)> {
        BUILT_IN.into_iter().chain(
            self.custom
                .iter()
                .map(|preset| (preset.name.as_str(), preset.gains)),
        )
    }

    pub fn preset_count(&self) -> usize {
        BUILT_IN.len() + self.custom.len()
    }

    pub fn save_preset(&mut self, name: &str) -> Result<usize, &'static str> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 40 || name.chars().any(char::is_control) {
            return Err("Use a name with 1–40 printable characters.");
        }
        if BUILT_IN
            .iter()
            .any(|(built_in, _)| built_in.eq_ignore_ascii_case(name))
        {
            return Err("Choose a name different from the built-in presets.");
        }
        let preset = Preset {
            name: name.to_owned(),
            gains: self.gains,
        };
        let index = self
            .custom
            .iter()
            .position(|item| item.name.eq_ignore_ascii_case(name));
        if let Some(index) = index {
            self.custom[index] = preset;
            Ok(BUILT_IN.len() + index)
        } else {
            self.custom.push(preset);
            Ok(self.preset_count() - 1)
        }
    }

    pub fn output_gains(&self) -> Gains {
        if self.enabled {
            self.gains
        } else {
            [0; BANDS.len()]
        }
    }
}

pub fn sanitize(gains: Gains) -> Gains {
    gains.map(|gain| gain.clamp(-MAX_GAIN, MAX_GAIN))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_presets_and_bypass_survive_reopening() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("equalizer.json");
        let mut settings = Settings { gains: [5, 3, 0, -1, -2], ..Settings::default() };
        let index = settings.save_preset(" Night ").unwrap();
        assert!(settings.save_preset("flat").is_err());
        settings.gains[0] = 2;
        assert_eq!(settings.save_preset("night").unwrap(), index);
        settings.enabled = false;
        settings.write(&path).unwrap();

        let reopened = Settings::read(&path).unwrap();
        assert_eq!(
            reopened.presets().nth(index),
            Some(("night", [2, 3, 0, -1, -2]))
        );
        assert_eq!(reopened.gains, [2, 3, 0, -1, -2]);
        assert_eq!(reopened.output_gains(), [0; 5]);
    }
}
