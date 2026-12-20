use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Default)]
pub(crate) struct Cancellation {
    stopped: Arc<AtomicBool>,
    trust_existing: Arc<AtomicBool>,
    progress: Arc<std::sync::Mutex<Preparation>>,
    #[cfg(target_os = "linux")]
    native: gio::Cancellable,
}

#[derive(Default)]
struct Preparation {
    comparison: Option<(usize, usize)>,
    activity: Option<(String, std::time::Instant)>,
    bytes: u64,
}

impl Cancellation {
    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        #[cfg(target_os = "linux")]
        gio::prelude::CancellableExt::cancel(&self.native);
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    pub(crate) fn trust_existing(&self) {
        self.trust_existing.store(true, Ordering::Relaxed);
    }

    pub(crate) fn trusts_existing(&self) -> bool {
        self.trust_existing.load(Ordering::Relaxed)
    }

    pub(crate) fn preparation(&self) -> Option<String> {
        let progress = self.progress.lock().unwrap();
        let (activity, started) = progress.activity.as_ref()?;
        let checked = progress
            .comparison
            .map_or_else(String::new, |(done, total)| {
                format!("Comparing files: {done}/{total} checked · ")
            });
        let bytes = if progress.bytes == 0 {
            String::new()
        } else {
            format!(" · {} MiB checked", progress.bytes / (1024 * 1024))
        };
        let elapsed = started.elapsed().as_secs();
        Some(format!("{checked}{activity}{bytes} · {elapsed}s"))
    }

    fn activity(&self, action: &str, path: Option<&Path>) {
        let mut progress = self.progress.lock().unwrap();
        let label = match path.and_then(Path::file_name) {
            Some(name) => format!("{action} {}", name.to_string_lossy()),
            None => action.to_owned(),
        };
        progress.activity = Some((label, std::time::Instant::now()));
        progress.bytes = 0;
    }

    fn check(&self) -> Result<()> {
        ensure!(!self.stopped(), "Sync cancelled");
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Signature {
    bytes: u64,
    modified: std::time::SystemTime,
}

impl Signature {
    fn read(meta: &fs::Metadata) -> Option<Self> {
        Some(Self {
            bytes: meta.len(),
            modified: meta.modified().ok()?,
        })
    }
}

#[derive(Clone)]
struct TargetMetadata {
    bytes: u64,
    signature: Option<Signature>,
}

impl From<&fs::Metadata> for TargetMetadata {
    fn from(meta: &fs::Metadata) -> Self {
        Self {
            bytes: meta.len(),
            signature: Signature::read(meta),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct VerifiedFile {
    source: PathBuf,
    source_sig: Signature,
    target_sig: Signature,
}

type Verified = BTreeMap<PathBuf, VerifiedFile>;

fn save_verified(cache: Option<&Path>, destination: &Path, verified: &Verified) -> Result<()> {
    if let Some(cache) = cache {
        let mut file =
            tempfile::NamedTempFile::new_in(cache.parent().context("Missing cache directory")?)?;
        serde_json::to_writer(&mut file, &(destination, verified))?;
        file.persist(cache)?;
    }
    Ok(())
}

fn remember(
    verified: &mut Verified,
    key: &Path,
    source: &Path,
    source_meta: &fs::Metadata,
    target_meta: &TargetMetadata,
) {
    if let (Some(source_sig), Some(target_sig)) =
        (Signature::read(source_meta), target_meta.signature.clone())
    {
        verified.insert(
            key.to_owned(),
            VerifiedFile {
                source: source.to_owned(),
                source_sig,
                target_sig,
            },
        );
    }
}

const USAGE: &str = "stash sync phones
stash sync save NAME (--folder SOURCE | --library) [--phone URI] --to DESTINATION
stash sync run NAME [--apply]";

#[derive(Clone, Deserialize, Serialize)]
pub(crate) enum Source {
    Folder(PathBuf),
    Library,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Profile {
    pub(crate) source: Source,
    pub(crate) destination: PathBuf,
    pub(crate) phone: Option<String>,
    #[serde(default)]
    pub(crate) on_connect: bool,
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    match args.as_slice() {
        [] => println!("{USAGE}"),
        [command] if command == "phones" => {
            for phone in crate::mtp::discover() {
                println!("{}\t{}", phone.name, phone.uri);
            }
        }
        [command, name, source, rest @ ..] if command == "save" => {
            let (source, rest) = match rest {
                [path, rest @ ..] if source == "--folder" => {
                    (Source::Folder(Path::new(path).canonicalize()?), rest)
                }
                _ if source == "--library" => (Source::Library, rest),
                _ => bail!("{USAGE}"),
            };
            let (phone, destination) = match rest {
                [to, dest] if to == "--to" => (None, Path::new(dest).canonicalize()?),
                [phone, uri, to, dest] if phone == "--phone" && to == "--to" => {
                    let uri = uri.to_str().context("Invalid phone URI")?;
                    ensure!(
                        crate::mtp::discover().iter().any(|phone| phone.uri == uri),
                        "Select a connected phone from stash sync phones"
                    );
                    let dest = PathBuf::from(dest);
                    ensure!(
                        !dest.as_os_str().is_empty()
                            && dest
                                .components()
                                .all(|part| matches!(part, Component::Normal(_))),
                        "Use a phone-relative folder, such as Internal shared storage/Music"
                    );
                    (Some(uri.to_owned()), dest)
                }
                _ => bail!("{USAGE}"),
            };
            save_profile(
                name,
                &Profile {
                    source,
                    destination,
                    phone,
                    on_connect: false,
                },
                false,
            )?;
            println!("Saved sync profile {}", name.to_string_lossy());
        }
        [command, name, options @ ..] if command == "run" => {
            ensure!(
                options.is_empty() || matches!(options, [apply] if apply == "--apply"),
                "{USAGE}"
            );
            let path = profile_path(name)?;
            let profile: Profile = serde_json::from_reader(File::open(&path)?)?;
            let cancel = Cancellation::default();
            let plan = plan_named(name, profile, &cancel)?;
            for change in plan.changes() {
                println!("{change}");
            }
            println!(
                "{} file(s) to transfer to {}",
                plan.len(),
                plan.destination.display()
            );
            if !options.is_empty() {
                plan.apply(&cancel, |index, total, path| {
                    println!("[{index}/{total}] {}", path.display())
                })?;
            }
        }
        _ => bail!("{USAGE}"),
    }
    Ok(())
}

fn profile_path(name: &OsString) -> Result<PathBuf> {
    let name = name.to_str().context("Invalid profile name")?;
    ensure!(
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
        "Use letters, numbers, hyphens, or underscores in profile names"
    );
    Ok(crate::config::AppConfig::config_file_path()
        .context("Stash config unavailable")?
        .with_file_name("sync-profiles")
        .join(format!("{name}.json")))
}

pub(crate) fn save_profile(name: &OsString, profile: &Profile, replace: bool) -> Result<()> {
    let path = profile_path(name)?;
    let directory = path.parent().context("Missing profile directory")?;
    fs::create_dir_all(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer_pretty(&mut file, profile)?;
    if replace {
        file.persist(path)?;
    } else {
        file.persist_noclobber(path)
            .context("Could not save sync profile")?;
    }
    Ok(())
}

pub(crate) fn remove_profile(name: &str) -> Result<()> {
    fs::remove_file(profile_path(&name.into())?)?;
    Ok(())
}

pub(crate) fn list_profiles() -> Result<Vec<(String, Profile)>> {
    let sample = profile_path(&"profile".into())?;
    let entries = match fs::read_dir(sample.parent().context("Missing profile directory")?) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut profiles = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json")
            && let Some(name) = path.file_stem().and_then(|stem| stem.to_str())
        {
            let profile = serde_json::from_reader(File::open(&path)?)
                .with_context(|| format!("Read profile {name}"))?;
            profiles.push((name.to_owned(), profile));
        }
    }
    profiles.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(profiles)
}

pub(crate) fn profile_for_picker(source: Source, destination: PathBuf) -> Result<Profile> {
    ensure!(destination.is_dir(), "Select a destination folder");
    #[cfg(target_os = "linux")]
    if destination.starts_with(crate::mtp::mount_dir()) {
        let uri = crate::mtp::destination_uri(&destination)
            .context("Select a folder inside Android phone storage")?;
        let host = uri
            .strip_prefix("mtp://")
            .and_then(|path| path.split('/').next())
            .context("Missing phone address")?;
        let root = format!("mtp://{host}/");
        let mount = crate::mtp::mounted_phone(&root).context("Phone is no longer mounted")?;
        return Ok(Profile {
            source,
            destination: destination.strip_prefix(mount)?.to_owned(),
            phone: Some(root),
            on_connect: false,
        });
    }
    Ok(Profile {
        source,
        destination: destination.canonicalize()?,
        phone: None,
        on_connect: false,
    })
}

fn phone_host(uri: &str) -> Option<std::borrow::Cow<'_, str>> {
    urlencoding::decode(uri.strip_prefix("mtp://")?.split('/').next()?).ok()
}

pub(crate) fn can_auto_sync(profile: &Profile) -> bool {
    profile
        .phone
        .as_deref()
        .and_then(phone_host)
        .is_some_and(|host| !host.is_empty() && !host.starts_with("[usb:"))
}

pub(crate) fn phone_connected(profile: &Profile, phones: &[crate::mtp::Phone]) -> bool {
    profile
        .phone
        .as_deref()
        .and_then(phone_host)
        .is_some_and(|host| {
            phones
                .iter()
                .any(|phone| phone_host(&phone.uri).is_some_and(|seen| seen == host))
        })
}

pub(crate) struct Plan {
    destination: PathBuf,
    phone: bool,
    files: Vec<(PathBuf, PathBuf, bool)>,
    _profile_lock: Option<File>,
    cache: Option<PathBuf>,
    verified: Verified,
}

impl Plan {
    pub(crate) fn changes(&self) -> impl Iterator<Item = String> + '_ {
        self.files.iter().map(|(_, target, existing)| {
            format!(
                "{} {}",
                if *existing { "Update" } else { "Add" },
                target
                    .strip_prefix(&self.destination)
                    .unwrap_or(target)
                    .display()
            )
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.files.len()
    }

    pub(crate) fn apply(
        mut self,
        cancel: &Cancellation,
        mut progress: impl FnMut(usize, usize, &Path),
    ) -> Result<()> {
        let result = (|| {
            for (index, (source, target, existing)) in self.files.iter().enumerate() {
                cancel.check()?;
                let parent = target.parent().context("Missing destination parent")?;
                check_parents(&self.destination, parent.strip_prefix(&self.destination)?)?;
                fs::create_dir_all(parent)?;
                progress(index + 1, self.files.len(), target);
                let source_meta = source.metadata()?;
                transfer(source, target, *existing, self.phone, cancel)
                    .with_context(|| format!("Copy {}", target.display()))?;
                let target_meta = target.metadata()?;
                if Signature::read(&source_meta) == Signature::read(&source.metadata()?)
                    && source_meta.len() == target_meta.len()
                {
                    remember(
                        &mut self.verified,
                        target.strip_prefix(&self.destination)?,
                        source,
                        &source_meta,
                        &TargetMetadata::from(&target_meta),
                    );
                }
            }
            Ok(())
        })();
        let saved = save_verified(self.cache.as_deref(), &self.destination, &self.verified);
        result.and(saved)
    }
}

pub(crate) fn plan_for_picker(
    source: Source,
    destination: PathBuf,
    cancel: &Cancellation,
) -> Result<Plan> {
    plan_profile(profile_for_picker(source, destination)?, None, cancel)
}

fn plan_profile(profile: Profile, cache: Option<PathBuf>, cancel: &Cancellation) -> Result<Plan> {
    let phone = profile.phone.is_some();
    let destination = match profile.phone {
        Some(uri) => {
            cancel.activity("Opening phone storage", None);
            crate::mtp::mount_phone(&uri)
                .map_err(anyhow::Error::msg)?
                .join(profile.destination)
        }
        None => profile.destination,
    };
    plan(profile.source, destination, phone, cache, cancel)
}

pub(crate) fn plan_named(name: &OsString, profile: Profile, cancel: &Cancellation) -> Result<Plan> {
    let path = profile_path(name)?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("lock"))?;
    lock.try_lock().context("This profile is already running")?;
    let mut plan = plan_profile(profile, Some(path.with_extension("verified")), cancel)?;
    plan._profile_lock = Some(lock);
    Ok(plan)
}

fn plan(
    source: Source,
    destination: PathBuf,
    phone: bool,
    cache: Option<PathBuf>,
    cancel: &Cancellation,
) -> Result<Plan> {
    cancel.check()?;
    cancel.activity("Opening destination", Some(&destination));
    let destination = destination.canonicalize().with_context(|| {
        format!(
            "Open the selected destination folder: {}",
            destination.display()
        )
    })?;
    ensure!(destination.is_dir(), "Destination must be a folder");

    let (roots, library) = match source {
        Source::Folder(path) => (vec![path], false),
        Source::Library => (
            crate::config::AppConfig::load()
                .music_folders
                .iter()
                .map(|path| crate::config::resolve_path(path))
                .collect(),
            true,
        ),
    };
    let mut files = std::collections::BTreeMap::new();
    let mut usable_roots = 0;
    for root in roots {
        cancel.activity("Scanning source folder", Some(&root));
        #[cfg(target_os = "linux")]
        if library && phone && root.starts_with(crate::mtp::mount_dir()) {
            continue;
        }
        let root = root
            .canonicalize()
            .with_context(|| format!("Open source: {}", root.display()))?;
        ensure!(
            root.is_dir() && !destination.starts_with(&root) && !root.starts_with(&destination),
            "Source {} overlaps destination {}. Choose a separate destination folder.",
            root.display(),
            destination.display()
        );
        usable_roots += 1;
        let prefix = if library {
            Path::new(
                root.file_name()
                    .context("Library folder must have a name")?,
            )
        } else {
            Path::new("")
        };
        for entry in walkdir::WalkDir::new(&root) {
            cancel.check()?;
            let entry = entry?;
            let path = entry.path();
            if !entry.file_type().is_file()
                || (library && !crate::search::matches_audio_extension(path))
            {
                continue;
            }
            let relative = prefix.join(path.strip_prefix(&root)?);
            if let Some(previous) = files.insert(relative.clone(), path.to_owned()) {
                ensure!(
                    previous == path,
                    "Multiple library files map to {}",
                    relative.display()
                );
            }
        }
    }

    ensure!(
        usable_roots > 0,
        "No eligible music folders. Add a local source in Library."
    );
    let previous: Verified = cache
        .as_ref()
        .and_then(|file| File::open(file).ok())
        .and_then(|file| serde_json::from_reader::<_, (PathBuf, Verified)>(file).ok())
        .filter(|(cached_destination, _)| cached_destination == &destination)
        .map(|(_, files)| files)
        .unwrap_or_default();
    let mut verified = previous.clone();
    let mut plan = Vec::new();
    let mut parents = DestinationIndex::new(&destination, phone, cancel);
    let mut alternatives = std::collections::HashMap::new();
    if library && phone {
        for relative in files.keys() {
            let flat = relative.iter().skip(1).collect::<PathBuf>();
            *alternatives.entry(flat).or_insert(0) += 1;
        }
    }
    let canonical_targets: std::collections::HashSet<_> = files.keys().cloned().collect();
    let total = files.len();
    for (index, (relative, source)) in files.into_iter().enumerate() {
        if index != 0 && (index % 32 == 0 || cancel.stopped()) {
            save_verified(cache.as_deref(), &destination, &verified)?;
        }
        cancel.check()?;
        cancel.progress.lock().unwrap().comparison = Some((index, total));
        cancel.activity("Checking destination for", Some(&source));
        let target = destination.join(&relative);
        let source_meta = source.metadata()?;
        if let Some(meta) = parents.metadata(&relative)? {
            if identical(
                &previous,
                &relative,
                &source,
                &source_meta,
                &target,
                &meta,
                phone,
                cancel,
            )? {
                remember(&mut verified, &relative, &source, &source_meta, &meta);
            } else {
                plan.push((source, target, true));
            }
            continue;
        }
        // Reconoce una biblioteca que ya estaba copiada directamente en Music.
        if library && phone {
            let flat = relative.iter().skip(1).collect::<PathBuf>();
            if alternatives.get(&flat) == Some(&1)
                && !canonical_targets.contains(&flat)
                && let Some(meta) = parents.metadata(&flat)?
            {
                let existing = destination.join(&flat);
                if identical(
                    &previous,
                    &flat,
                    &source,
                    &source_meta,
                    &existing,
                    &meta,
                    phone,
                    cancel,
                )? {
                    remember(&mut verified, &flat, &source, &source_meta, &meta);
                    continue;
                }
                if let Some(known) = previous.get(&flat).filter(|known| known.source == source) {
                    verified.insert(flat, known.clone());
                    plan.push((source, existing, true));
                    continue;
                }
            }
        }
        plan.push((source, target, false));
    }
    cancel.activity("Saving verified files", None);
    save_verified(cache.as_deref(), &destination, &verified)?;
    *cancel.progress.lock().unwrap() = Preparation::default();
    Ok(Plan {
        destination,
        phone,
        files: plan,
        _profile_lock: None,
        cache,
        verified,
    })
}

struct DestinationIndex<'a> {
    root: &'a Path,
    phone: bool,
    cancel: &'a Cancellation,
    parents: std::collections::HashMap<PathBuf, bool>,
    entries: std::collections::HashMap<PathBuf, PhoneDirectory>,
}

impl<'a> DestinationIndex<'a> {
    fn new(root: &'a Path, phone: bool, cancel: &'a Cancellation) -> Self {
        Self {
            root,
            phone,
            cancel,
            parents: Default::default(),
            entries: Default::default(),
        }
    }

    fn metadata(&mut self, relative: &Path) -> Result<Option<TargetMetadata>> {
        let parent = relative.parent().context("Missing destination parent")?;
        let exists = match self.parents.get(parent) {
            Some(exists) => *exists,
            None => {
                let exists = check_parents(self.root, parent)?;
                self.parents.insert(parent.to_owned(), exists);
                exists
            }
        };
        if !exists {
            return Ok(None);
        }
        if self.phone {
            if !self.entries.contains_key(parent) {
                let folder = self.root.join(parent);
                self.cancel.activity("Listing phone folder", Some(&folder));
                let entries = list_phone_folder(&folder, self.cancel)?;
                self.cancel
                    .activity("Checking destination for", Some(relative));
                self.entries.insert(parent.to_owned(), entries);
            }
            let name = relative.file_name().context("Missing requested filename")?;
            match self.entries[parent].get(name) {
                None => return Ok(None),
                Some(Some(meta)) => return Ok(Some(meta.clone())),
                Some(None) => {}
            }
        }
        let target = self.root.join(relative);
        match target.symlink_metadata() {
            Ok(meta) => {
                ensure!(
                    meta.is_file(),
                    "Destination is not a regular file: {}",
                    target.display()
                );
                Ok(Some(TargetMetadata::from(&meta)))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("Read {}", target.display())),
        }
    }
}

type PhoneDirectory = std::collections::HashMap<OsString, Option<TargetMetadata>>;

fn list_phone_folder(path: &Path, cancel: &Cancellation) -> Result<PhoneDirectory> {
    #[cfg(target_os = "linux")]
    if let Some(uri) = crate::mtp::destination_uri(path) {
        use gio::prelude::{FileEnumeratorExt, FileExt};
        let entries = gio::File::for_uri(&uri)
            .enumerate_children(
                "standard::name,standard::type,standard::size,time::modified,time::modified-usec,time::modified-nsec",
                gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                Some(&cancel.native),
            )
            .with_context(|| format!("List phone folder {}", path.display()))?;
        let mut files = PhoneDirectory::new();
        while let Some(info) = entries.next_file(Some(&cancel.native))? {
            let meta = if info.file_type() == gio::FileType::Regular
                && info.has_attribute("standard::size")
                && info.has_attribute("time::modified")
                && let Ok(bytes) = u64::try_from(info.size())
            {
                let seconds = info.attribute_uint64("time::modified");
                let nanos = if info.has_attribute("time::modified-nsec") {
                    info.attribute_uint32("time::modified-nsec")
                } else {
                    info.attribute_uint32("time::modified-usec") * 1_000
                };
                let signature = std::time::UNIX_EPOCH
                    .checked_add(std::time::Duration::new(seconds, nanos))
                    .map(|modified| Signature { bytes, modified });
                Some(TargetMetadata { bytes, signature })
            } else {
                None
            };
            files.insert(info.name().into_os_string(), meta);
        }
        return Ok(files);
    }
    fs::read_dir(path)?
        .map(|entry| {
            cancel.check()?;
            Ok((entry?.file_name(), None))
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn identical(
    previous: &Verified,
    key: &Path,
    source: &Path,
    source_meta: &fs::Metadata,
    target: &Path,
    target_meta: &TargetMetadata,
    phone: bool,
    cancel: &Cancellation,
) -> Result<bool> {
    if source_meta.len() != target_meta.bytes {
        return Ok(false);
    }
    if previous.get(key).is_some_and(|entry| {
        entry.source == source
            && Signature::read(source_meta).as_ref() == Some(&entry.source_sig)
            && target_meta.signature.as_ref() == Some(&entry.target_sig)
    }) {
        return Ok(true);
    }
    if phone
        && cancel.trusts_existing()
        && !previous.contains_key(key)
        && target_meta.signature.is_some()
    {
        return Ok(true);
    }
    same_contents(source, target, cancel)
}

fn check_parents(root: &Path, parent: &Path) -> Result<bool> {
    let mut directory = root.to_owned();
    for part in parent.components() {
        directory.push(part);
        match directory.symlink_metadata() {
            Ok(meta) => ensure!(
                meta.is_dir(),
                "Blocked destination folder: {}",
                directory.display()
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}

fn same_contents(source: &Path, target: &Path, cancel: &Cancellation) -> Result<bool> {
    // El teléfono puede reportar otra fecha aunque el archivo sea idéntico.
    cancel.activity("Verifying contents of", Some(source));
    let (mut source, mut target) = (File::open(source)?, File::open(target)?);
    let (mut left, mut right) = ([0; 65536], [0; 65536]);
    let mut checked = 0u64;
    loop {
        cancel.check()?;
        let count = source.read(&mut left)?;
        if count == 0 {
            return Ok(target.read(&mut right[..1])? == 0);
        }
        match target.read_exact(&mut right[..count]) {
            Ok(()) if left[..count] == right[..count] => {
                let previous_mib = checked / (1024 * 1024);
                checked += count as u64;
                if checked / (1024 * 1024) != previous_mib {
                    cancel.progress.lock().unwrap().bytes = checked;
                }
            }
            Ok(()) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(error) => return Err(error.into()),
        }
    }
}

fn transfer(
    source: &Path,
    target: &Path,
    existing: bool,
    phone: bool,
    cancel: &Cancellation,
) -> Result<()> {
    if phone {
        #[cfg(target_os = "linux")]
        {
            use gio::prelude::FileExt;
            let uri = crate::mtp::destination_uri(target).context("Invalid MTP destination")?;
            let mut flags = gio::FileCopyFlags::TARGET_DEFAULT_PERMS;
            flags.set(gio::FileCopyFlags::OVERWRITE, existing);
            gio::File::for_path(source).copy(
                &gio::File::for_uri(&uri),
                flags,
                Some(&cancel.native),
                None,
            )?;
            return Ok(());
        }
        #[cfg(not(target_os = "linux"))]
        bail!("MTP sync is supported on Linux");
    }
    let mut input = File::open(source)?;
    let mut file =
        tempfile::NamedTempFile::new_in(target.parent().context("Missing destination parent")?)?;
    let mut buffer = [0; 65536];
    loop {
        cancel.check()?;
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        std::io::Write::write_all(&mut file, &buffer[..count])?;
    }
    cancel.check()?;
    if existing {
        file.persist(target)?;
    } else {
        file.persist_noclobber(target)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_match_only_trusts_unchecked_phone_files() {
        let folder = tempfile::tempdir().unwrap();
        let source = folder.path().join("source");
        let target = folder.path().join("target");
        let key = Path::new("track.mp3");
        fs::write(&source, b"new").unwrap();
        fs::write(&target, b"old").unwrap();
        let source_meta = source.metadata().unwrap();
        let target_meta = TargetMetadata::from(&target.metadata().unwrap());
        let cancel = Cancellation::default();
        let mut previous = Verified::new();
        assert!(
            !identical(
                &previous,
                key,
                &source,
                &source_meta,
                &target,
                &target_meta,
                true,
                &cancel
            )
            .unwrap()
        );
        cancel.trust_existing();
        assert!(
            identical(
                &previous,
                key,
                &source,
                &source_meta,
                &target,
                &target_meta,
                true,
                &cancel
            )
            .unwrap()
        );
        assert!(
            !identical(
                &previous,
                key,
                &source,
                &source_meta,
                &target,
                &target_meta,
                false,
                &cancel
            )
            .unwrap()
        );
        remember(&mut previous, key, &source, &source_meta, &target_meta);
        let mut changed = target_meta.clone();
        changed.signature.as_mut().unwrap().modified += std::time::Duration::from_secs(1);
        assert!(
            !identical(
                &previous,
                key,
                &source,
                &source_meta,
                &target,
                &changed,
                true,
                &cancel
            )
            .unwrap()
        );
    }
}
