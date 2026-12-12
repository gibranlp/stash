use anyhow::{Context, Result, bail};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::{self, Receiver},
};

#[derive(Clone, Copy)]
enum Format {
    Mp3,
    Wav,
    Flac,
    M4a,
}

impl Format {
    const ALL: [Self; 4] = [Self::Mp3, Self::Wav, Self::Flac, Self::M4a];

    fn extension(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Wav => "wav",
            Self::Flac => "flac",
            Self::M4a => "m4a",
        }
    }

    fn sample_rates(self) -> &'static [&'static str] {
        if matches!(self, Self::Mp3) {
            &SAMPLE_RATES[..4]
        } else {
            SAMPLE_RATES
        }
    }

    fn quality(self) -> (&'static str, &'static [&'static str], usize) {
        match self {
            Self::Mp3 | Self::M4a => (
                "Bitrate (kbps)",
                &["64", "96", "128", "160", "192", "256", "320"],
                4,
            ),
            Self::Wav => ("Bit depth", &["16-bit", "24-bit", "32-bit float"], 0),
            Self::Flac => ("Compression", &["0", "3", "5", "8", "12"], 2),
        }
    }
}

const SAMPLE_RATES: &[&str] = &["Source", "32000", "44100", "48000", "88200", "96000"];
const CHANNELS: &[&str] = &["Source", "Mono", "Stereo"];
const OUTPUT_MODES: &[&str] = &["Keep originals", "Replace originals"];

#[derive(Default, Clone, Copy)]
pub struct Settings {
    format: usize,
    quality: usize,
    sample_rate: usize,
    channels: usize,
    output_mode: usize,
}

impl Settings {
    pub fn new() -> Self {
        Self {
            quality: Format::Mp3.quality().2,
            ..Self::default()
        }
    }

    pub const ROWS: usize = 5;

    pub fn rows(self) -> [(&'static str, &'static str); Self::ROWS] {
        let format = Format::ALL[self.format];
        let (label, qualities, _) = format.quality();
        [
            ("Format", ["MP3", "WAV", "FLAC", "M4A (AAC)"][self.format]),
            (label, qualities[self.quality]),
            ("Sample rate (Hz)", format.sample_rates()[self.sample_rate]),
            ("Channels", CHANNELS[self.channels]),
            ("Output", OUTPUT_MODES[self.output_mode]),
        ]
    }

    pub fn change(&mut self, row: usize, direction: i32) {
        let (index, count) = match row {
            0 => (&mut self.format, Format::ALL.len()),
            1 => (
                &mut self.quality,
                Format::ALL[self.format].quality().1.len(),
            ),
            2 => (
                &mut self.sample_rate,
                Format::ALL[self.format].sample_rates().len(),
            ),
            3 => (&mut self.channels, CHANNELS.len()),
            _ => (&mut self.output_mode, OUTPUT_MODES.len()),
        };
        *index = (*index as i32 + direction).rem_euclid(count as i32) as usize;
        if row == 0 {
            let format = Format::ALL[self.format];
            self.quality = format.quality().2;
            if self.sample_rate >= format.sample_rates().len() {
                self.sample_rate = 0;
            }
        }
    }

    pub fn replaces_originals(self) -> bool {
        self.output_mode == 1
    }
}

pub enum Update {
    Started(String),
    Completed(Option<String>),
    Finished,
    Unavailable(String),
}

pub fn start(paths: Vec<PathBuf>, settings: Settings) -> std::io::Result<Receiver<Update>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("audio-conversion".into())
        .spawn(move || {
            match Command::new("ffmpeg").arg("-version").output() {
                Ok(output) if output.status.success() => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    let _ = sender.send(Update::Unavailable(
                        "Install FFmpeg and add it to PATH to convert audio.".into(),
                    ));
                    return;
                }
                result => {
                    let detail = match result {
                        Ok(output) => output.status.to_string(),
                        Err(error) => error.to_string(),
                    };
                    let _ = sender.send(Update::Unavailable(format!(
                        "Could not run FFmpeg ({detail})."
                    )));
                    return;
                }
            }

            for path in paths {
                let name = path
                    .file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy();
                if sender.send(Update::Started(name.to_string())).is_err() {
                    return;
                }
                let error = convert(&path, settings)
                    .err()
                    .map(|error| format!("{name} — {error:#}"));
                if sender.send(Update::Completed(error)).is_err() {
                    return;
                }
            }
            let _ = sender.send(Update::Finished);
        })?;
    Ok(receiver)
}

fn convert(source: &Path, settings: Settings) -> Result<()> {
    let original = fs::symlink_metadata(source).context("Could not read source")?;
    if !original.is_file() {
        bail!("Source must be a regular file");
    }
    let format = Format::ALL[settings.format];
    let destination = source.with_extension(format.extension());
    let replace = settings.replaces_originals();
    // Preserve the original spelling on case-insensitive filesystems.
    let same_format = source
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case(format.extension()));
    let directory = source
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let temporary = tempfile::Builder::new()
        .prefix(".stash-convert-")
        .suffix(&format!(".{}", format.extension()))
        .tempfile_in(directory)
        .context("Could not create temporary output")?
        .into_temp_path();

    let mut command = Command::new("ffmpeg");
    // Make both paths absolute so FFmpeg treats filenames containing colons or dashes as paths.
    let input = std::path::absolute(source)?;
    let output_path = std::path::absolute(&temporary)?;
    command
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-xerror",
            "-abort_on",
            "empty_output",
            "-y",
            "-i",
        ])
        .arg(&input)
        .args(["-map", "0:a:0", "-map_metadata", "0"]);
    let quality = format.quality().1[settings.quality];
    match format {
        Format::Mp3 | Format::M4a => {
            let codec = if matches!(format, Format::Mp3) {
                "libmp3lame"
            } else {
                "aac"
            };
            command.args(["-c:a", codec, "-b:a", &format!("{quality}k")]);
        }
        Format::Wav => {
            command.args([
                "-c:a",
                ["pcm_s16le", "pcm_s24le", "pcm_f32le"][settings.quality],
            ]);
        }
        Format::Flac => {
            command.args(["-c:a", "flac", "-compression_level", quality]);
        }
    }
    if settings.sample_rate != 0 {
        command.args(["-ar", format.sample_rates()[settings.sample_rate]]);
    }
    if settings.channels != 0 {
        command.args(["-ac", ["", "1", "2"][settings.channels]]);
    }
    let output = command
        .arg(output_path)
        .output()
        .context("Could not run FFmpeg")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "{}",
            stderr
                .lines()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("FFmpeg conversion failed")
        );
    }
    let converted = fs::OpenOptions::new().write(true).open(&temporary)?;
    if converted.metadata()?.len() == 0 {
        bail!("FFmpeg produced an empty file");
    }
    converted
        .sync_all()
        .context("Could not save converted audio")?;
    drop(converted);

    if replace {
        let current = fs::symlink_metadata(source).context("Source changed during conversion")?;
        if !current.is_file()
            || original.len() != current.len()
            || original.modified()? != current.modified()?
        {
            bail!("Source changed during conversion");
        }
        if same_format {
            temporary
                .persist(source)
                .context("Could not replace source")?;
        } else {
            temporary
                .persist_noclobber(&destination)
                .context("Could not save output")?;
            fs::remove_file(source).context("Output saved, but could not remove original")?;
        }
    } else {
        let stem = source.file_stem().context("Missing filename")?;
        let mut candidate = destination;
        let mut temporary = temporary;
        for number in 1.. {
            match temporary.persist_noclobber(&candidate) {
                Ok(()) => break,
                Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
                    temporary = error.path;
                    let mut name = stem.to_os_string();
                    name.push(format!(" ({number}).{}", format.extension()));
                    candidate = directory.join(name);
                }
                Err(error) => return Err(error).context("Could not save output"),
            }
        }
    }
    Ok(())
}
