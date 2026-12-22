//! Equalizer profiles and the rules that pick one per output, as an app stores them. Each named
//! profile is a file of its own, the unnamed one presets load into lives with the app's state.
//! Every reader here is lenient, so a hand-edited mistake drops one value instead of making the
//! whole file unreadable.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use anyhow::{Context as _, Result};
use music::equalizer::{Curve, Filter, Kind, MAX_FILTERS, PREAMP_RANGE, Preamp, Preset, Width};
use music::output::OutputId;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::files::replace;

/// How many equalizer edits can be undone.
const UNDO_STEPS: usize = 50;

/// A sound a device rule plays: a built-in preset, loaded into the unnamed profile the way
/// picking it does, or a stored profile by its name. The unnamed profile is never one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sound {
    Preset(Preset),
    Profile(String),
}

/// Which output a device rule is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleDevice {
    /// One output, by the key `Outputs::binding_key` gives it. Its name is only shown.
    Output(OutputId),
    /// Every output no other rule names.
    Other,
}

/// The sound to play once the sound moves to a device. A device has one rule at most.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceRule {
    pub device: RuleDevice,
    pub sound: Sound,
}

/// The playing profile's curves from before each edit and from before each undo, newest last.
/// It is kept in memory only and emptied when another profile plays.
#[derive(Default)]
pub struct History {
    undo: Vec<Curve>,
    redo: Vec<Curve>,
}

impl RuleDevice {
    /// The output's key, or `None` for every other output. Two rules are for the same device
    /// when their keys are equal, whatever names they were seen with.
    pub fn id(&self) -> Option<&str> {
        match self {
            Self::Output(output) => Some(&output.id),
            Self::Other => None,
        }
    }
}

impl History {
    /// Whether there is an edit to undo, and whether there is one to make again.
    pub fn steps(&self) -> (bool, bool) {
        (!self.undo.is_empty(), !self.redo.is_empty())
    }

    /// Remembers `curve`, the one an edit is about to replace, and forgets what was undone.
    pub fn record(&mut self, curve: &Curve) {
        if self.undo.len() == UNDO_STEPS {
            self.undo.remove(0);
        }
        self.undo.push(curve.clone());
        self.redo.clear();
    }

    /// Steps back from `current` and returns the curve to play instead.
    pub fn undo(&mut self, current: &Curve) -> Option<Curve> {
        let curve = self.undo.pop()?;
        self.redo.push(current.clone());
        Some(curve)
    }

    /// Steps forward from `current` again and returns the curve to play instead.
    pub fn redo(&mut self, current: &Curve) -> Option<Curve> {
        let curve = self.redo.pop()?;
        self.undo.push(current.clone());
        Some(curve)
    }
}

/// How a rule for every output no other rule names stores its output.
const OTHER_OUTPUTS: &str = "other";
/// The folder beside the settings file that holds one file per named profile.
pub const PROFILES_DIRECTORY: &str = "equalizer";
const PROFILE_EXTENSION: &str = "json";

/// One stored equalizer curve, in plain numbers and strings, so a hand-edited mistake drops one
/// filter instead of making the file unreadable. The name is empty for the profile Sonora made.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Profile {
    pub name: String,
    pub preamp: StoredPreamp,
    pub filters: Vec<StoredFilter>,
    /// The outputs an older Sonora bound this profile to. Read once to make device rules from,
    /// and never written back.
    #[serde(skip_serializing)]
    pub outputs: Vec<OutputId>,
    /// Whether an older Sonora played this profile on every output no profile named. Read once
    /// like `outputs`.
    #[serde(skip_serializing)]
    pub other_outputs: bool,
}

/// The named profiles as files: what each file was last read or written as, by file stem, so a
/// save writes only the profiles that changed and removes the files of the ones that are gone.
#[derive(Default)]
pub struct ProfileFiles {
    written: HashMap<String, String>,
}

/// One device rule as the settings file holds it: the output, or `"other"`, and either a
/// preset's id or a profile's name.
#[derive(Serialize)]
struct StoredRule<'a> {
    output: StoredDevice<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preset: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum StoredDevice<'a> {
    Output(&'a OutputId),
    Other(&'static str),
}

/// `"auto"` or a number of decibels.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StoredPreamp {
    Decibels(f64),
    Word(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct StoredFilter {
    kind: String,
    frequency: f64,
    gain: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    q: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    octaves: Option<f64>,
    enabled: bool,
}

/// The profiles an older Sonora kept in `settings.json`, made ready to store: one profile built
/// from its band gains when it had no profiles, and the outputs it bound to profiles made into
/// rules after `rules`, which win for a device both name.
pub fn migrate_profiles(
    mut profiles: Vec<Profile>,
    gains: &[f32],
    rules: &mut Vec<DeviceRule>,
) -> Vec<Profile> {
    if profiles.is_empty() {
        let gains: Vec<f64> = gains.iter().map(|gain| f64::from(*gain)).collect();
        profiles.push(Profile::of(&Curve::bands(&gains)));
    }
    let mut migrated = Vec::new();
    for profile in &mut profiles {
        let outputs = std::mem::take(&mut profile.outputs);
        let other = std::mem::take(&mut profile.other_outputs);
        if outputs.is_empty() && !other {
            continue;
        }
        let sound = match profile.name.is_empty() {
            true => Preset::matching(&profile.curve()).map(Sound::Preset),
            false => Some(Sound::Profile(profile.name.clone())),
        };
        let Some(sound) = sound else {
            log::warn!(
                "settings: dropping the outputs bound to the unnamed equalizer profile, whose curve is no preset"
            );
            continue;
        };
        let devices = outputs
            .into_iter()
            .map(RuleDevice::Output)
            .chain(other.then_some(RuleDevice::Other));
        migrated.extend(devices.map(|device| DeviceRule {
            device,
            sound: sound.clone(),
        }));
    }
    if !migrated.is_empty() {
        log::info!(
            "settings: made {} equalizer output bindings into device rules",
            migrated.len()
        );
        rules.extend(migrated);
    }
    profiles
}

/// The named profiles in `directory`, sorted by name, with what each file reads as recorded so
/// an unchanged profile is never written again. A missing folder holds none.
pub fn load_profiles(directory: &Path) -> (Vec<Profile>, ProfileFiles) {
    let mut files = ProfileFiles::default();
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (Vec::new(), files);
        }
        Err(error) => {
            log::warn!(
                "settings: cannot read the equalizer folder {}: {error}",
                directory.display()
            );
            return (Vec::new(), files);
        }
    };
    let mut profiles = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .extension()
            .is_none_or(|extension| extension != PROFILE_EXTENSION)
        {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let read = fs::read_to_string(&path)
            .context("cannot read")
            .and_then(|text| serde_json::from_str(&text).context("cannot parse"));
        let profile = match read {
            Ok(value) => Profile::read(value),
            Err(error) => {
                log::warn!(
                    "settings: skipping equalizer profile {}: {error:#}",
                    path.display()
                );
                continue;
            }
        };
        let Some(mut profile) = profile else {
            continue;
        };
        if profile.name.is_empty() {
            profile.name = stem.to_owned();
        }
        files.written.insert(stem.to_owned(), profile.file(stem));
        profiles.push(profile);
    }
    profiles.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.name.cmp(&right.name))
    });
    (profiles, files)
}

impl ProfileFiles {
    /// Writes every named profile in `profiles` whose file differs from what it was last read or
    /// written as, then removes the files of profiles that are gone or renamed, so a failed write
    /// never costs the old copy. A rename that only changes case removes first, which a file
    /// system that ignores case needs. A file this folder holds but Sonora did not load, such as
    /// one that does not read, is never written over.
    pub fn sync(&mut self, directory: &Path, profiles: &[Profile]) -> Result<()> {
        let managed: HashSet<String> = self
            .written
            .keys()
            .map(|stem| stem.to_lowercase())
            .collect();
        let mut wanted = HashMap::new();
        let mut taken = HashSet::new();
        for profile in profiles.iter().filter(|profile| !profile.name.is_empty()) {
            let stem = free_stem(&profile.name, |candidate| {
                let lower = candidate.to_lowercase();
                taken.contains(&lower)
                    || (!managed.contains(&lower) && profile_path(directory, candidate).exists())
            });
            taken.insert(stem.to_lowercase());
            let text = profile.file(&stem);
            wanted.insert(stem, text);
        }
        if !wanted.is_empty() {
            fs::create_dir_all(directory)
                .with_context(|| format!("cannot create {}", directory.display()))?;
        }
        let (recased, gone): (Vec<String>, Vec<String>) = self
            .written
            .keys()
            .filter(|stem| !wanted.contains_key(*stem))
            .cloned()
            .partition(|stem| taken.contains(&stem.to_lowercase()));
        for stem in recased {
            self.remove(directory, &stem)?;
        }
        for (stem, text) in &wanted {
            if self.written.get(stem) == Some(text) {
                continue;
            }
            replace(&profile_path(directory, stem), text.as_bytes())
                .with_context(|| format!("cannot write equalizer profile {stem}"))?;
            self.written.insert(stem.clone(), text.clone());
        }
        for stem in gone {
            self.remove(directory, &stem)?;
        }
        Ok(())
    }

    fn remove(&mut self, directory: &Path, stem: &str) -> Result<()> {
        match fs::remove_file(profile_path(directory, stem)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("cannot remove equalizer profile {stem}"));
            }
        }
        self.written.remove(stem);
        Ok(())
    }
}

impl Profile {
    /// The flat ten-band profile a first run starts with.
    pub fn flat() -> Self {
        Self::of(&Curve::bands(&[]))
    }

    /// The profile's name, empty for the one presets load into.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether this is the profile presets load into, which has no name and no file.
    pub fn is_unnamed(&self) -> bool {
        self.name.is_empty()
    }

    pub fn of(curve: &Curve) -> Self {
        let mut profile = Self::default();
        profile.store(curve);
        profile
    }

    /// Every profile in an older Sonora's list that is an object, a filter that does not read dropped
    /// and logged and a preamp that does not read taken as automatic.
    pub fn read_all<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Self>, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let serde_json::Value::Array(items) = value else {
            log::warn!(
                "settings: equalizer_profiles is not a list, starting over with one; the stored value is replaced the next time settings are saved"
            );
            return Ok(Vec::new());
        };
        Ok(items.into_iter().filter_map(Self::read).collect())
    }

    /// Reads one stored profile, dropping and logging what does not make a valid one. `None` for a
    /// value that is no object.
    pub fn read(value: serde_json::Value) -> Option<Self> {
        let serde_json::Value::Object(mut fields) = value else {
            log::warn!(
                "settings: dropping an equalizer profile that is not an object; it is gone the next time settings are saved"
            );
            return None;
        };
        let mut profile = Self::default();
        if let Some(name) = profile_field(&mut fields, "name") {
            profile.name = name;
        }
        match profile_field(&mut fields, "preamp") {
            Some(StoredPreamp::Decibels(db)) if !PREAMP_RANGE.contains(&db) => log::warn!(
                "settings: equalizer preamp {db} dB is outside {PREAMP_RANGE:?}, taking auto; the stored value is replaced the next time settings are saved"
            ),
            Some(StoredPreamp::Word(word)) if word != "auto" => log::warn!(
                "settings: equalizer preamp {word:?} is not a number nor auto, taking auto; the stored value is replaced the next time settings are saved"
            ),
            Some(preamp) => profile.preamp = preamp,
            None => {}
        }
        let filters: Vec<serde_json::Value> =
            profile_field(&mut fields, "filters").unwrap_or_default();
        profile.filters = filters
            .into_iter()
            .filter_map(|filter| {
                serde_json::from_value::<StoredFilter>(filter)
                    .map_err(anyhow::Error::from)
                    .and_then(|filter| filter.parse())
                    .map(|filter| StoredFilter::of(&filter))
                    .map_err(|error| {
                        log::warn!(
                            "settings: dropping an equalizer filter, gone the next time settings are saved: {error:#}"
                        );
                    })
                    .ok()
            })
            .collect();
        let outputs: Vec<serde_json::Value> =
            profile_field(&mut fields, "outputs").unwrap_or_default();
        profile.outputs = outputs
            .into_iter()
            .filter_map(|output| match serde_json::from_value::<OutputId>(output) {
                Ok(output) if !output.id.is_empty() => Some(output),
                _ => {
                    log::warn!(
                        "settings: dropping an equalizer profile's output that has no id and name, gone the next time settings are saved"
                    );
                    None
                }
            })
            .collect();
        profile.other_outputs = profile_field(&mut fields, "other_outputs").unwrap_or(false);
        if profile.filters.len() > MAX_FILTERS {
            log::warn!(
                "settings: dropping {} equalizer filters past the first {MAX_FILTERS}",
                profile.filters.len() - MAX_FILTERS
            );
            profile.filters.truncate(MAX_FILTERS);
        }
        Some(profile)
    }

    /// The profile's file as it is saved under `stem`. The name is written only when the stem
    /// cannot carry it.
    fn file(&self, stem: &str) -> String {
        let mut value: serde_json::Value = serde_json::to_vec(self)
            .and_then(|text| serde_json::from_slice(&text))
            .unwrap_or_default();
        if let Some(fields) = value.as_object_mut()
            && self.name == stem
        {
            fields.remove("name");
        }
        let mut text = serde_json::to_string_pretty(&value).unwrap_or_default();
        text.push('\n');
        text
    }

    /// Takes in `curve` and keeps the name.
    pub fn store(&mut self, curve: &Curve) {
        self.preamp = match curve.preamp() {
            Preamp::Auto => StoredPreamp::default(),
            Preamp::Manual(db) => StoredPreamp::Decibels(db),
        };
        self.filters = curve.filters().iter().map(StoredFilter::of).collect();
    }

    /// The curve as stored. `read` already dropped, and logged, what does not make a valid
    /// curve, so this only converts.
    pub fn curve(&self) -> Curve {
        let preamp = match self.preamp {
            StoredPreamp::Decibels(db) if PREAMP_RANGE.contains(&db) => Preamp::Manual(db),
            _ => Preamp::Auto,
        };
        let filters = self
            .filters
            .iter()
            .filter_map(|filter| filter.parse().ok())
            .take(MAX_FILTERS)
            .collect();
        Curve::new(preamp, filters).expect("the preamp and every filter were checked")
    }
}

/// Reads a profile the way `read` does, for the unnamed profile kept in `state.sqlite`.
impl<'de> Deserialize<'de> for Profile {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        Ok(Self::read(value).unwrap_or_default())
    }
}

impl Default for StoredPreamp {
    fn default() -> Self {
        Self::Word("auto".to_owned())
    }
}

impl StoredFilter {
    fn of(filter: &Filter) -> Self {
        let (q, octaves) = match filter.width() {
            Width::Q(q) => (Some(q), None),
            Width::Octaves(octaves) => (None, Some(octaves)),
        };
        Self {
            kind: filter.kind().id().to_owned(),
            frequency: filter.frequency(),
            gain: filter.gain(),
            q,
            octaves,
            enabled: filter.enabled(),
        }
    }

    fn parse(&self) -> Result<Filter> {
        let kind = Kind::from_id(&self.kind)
            .with_context(|| format!("unknown filter kind {:?}", self.kind))?;
        let width = match (self.q, self.octaves) {
            (Some(q), _) => Width::Q(q),
            (None, Some(octaves)) => Width::Octaves(octaves),
            (None, None) => anyhow::bail!("a filter needs a q or a width in octaves"),
        };
        Ok(Filter::new(
            kind,
            self.frequency,
            self.gain,
            width,
            self.enabled,
        )?)
    }
}

impl Default for StoredFilter {
    fn default() -> Self {
        Self {
            kind: Kind::Peak.id().to_owned(),
            frequency: 1_000.,
            gain: 0.,
            q: None,
            octaves: None,
            enabled: true,
        }
    }
}

/// The device rules as stored: every entry that reads as a rule, the rest dropped and logged,
/// and anything but a list read as none.
pub fn read_rules<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<DeviceRule>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    let serde_json::Value::Array(items) = value else {
        log::warn!(
            "settings: equalizer_rules is not a list, starting with none; the stored value is replaced the next time settings are saved"
        );
        return Ok(Vec::new());
    };
    Ok(items
        .into_iter()
        .filter_map(|item| {
            let rule = read_rule(&item);
            if rule.is_none() {
                log::warn!(
                    "settings: dropping the equalizer rule {item}, which needs an output and a known preset or a profile name; it is gone the next time settings are saved"
                );
            }
            rule
        })
        .collect())
}

/// Writes the device rules as `read_rules` reads them.
pub fn write_rules<S: Serializer>(rules: &[DeviceRule], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(rules.iter().map(|rule| {
        let output = match &rule.device {
            RuleDevice::Output(output) => StoredDevice::Output(output),
            RuleDevice::Other => StoredDevice::Other(OTHER_OUTPUTS),
        };
        let (preset, profile) = match &rule.sound {
            Sound::Preset(preset) => (Some(preset.id()), None),
            Sound::Profile(name) => (None, Some(name.as_str())),
        };
        StoredRule {
            output,
            preset,
            profile,
        }
    }))
}

/// The band gains an older Sonora saved: a band that is not a number reads as 0 dB, so the
/// bands after it keep their places, and anything but a list reads as none.
pub fn read_gains<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<f32>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    let serde_json::Value::Array(gains) = value else {
        log::warn!(
            "settings: equalizer_bands {value} is not a list, ignoring it; the key is dropped the next time settings are saved"
        );
        return Ok(Vec::new());
    };
    Ok(gains
        .iter()
        .map(|gain| match gain.as_f64() {
            Some(gain) => gain as f32,
            None => {
                log::warn!(
                    "settings: equalizer band {gain} is not a number, taking 0 dB; equalizer_bands is dropped the next time settings are saved"
                );
                0.
            }
        })
        .collect())
}

/// Field `key` of a stored equalizer profile, or `None` with a warning when it is there but does
/// not read as a `T`, so one mistyped field never drops the profile.
fn profile_field<T: DeserializeOwned>(
    fields: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<T> {
    serde_json::from_value(fields.remove(key)?)
        .map_err(|error| {
            log::warn!(
                "settings: an equalizer profile's {key} does not read, taking the default; the stored value is replaced the next time settings are saved: {error}"
            );
        })
        .ok()
}

/// One stored device rule, or `None` when its output or its sound does not read.
fn read_rule(item: &serde_json::Value) -> Option<DeviceRule> {
    let device = match item.get("output")? {
        serde_json::Value::String(word) if word == OTHER_OUTPUTS => RuleDevice::Other,
        output => serde_json::from_value::<OutputId>(output.clone())
            .ok()
            .filter(|output| !output.id.is_empty())
            .map(RuleDevice::Output)?,
    };
    let text = |key| item.get(key).and_then(serde_json::Value::as_str);
    let sound = match (text("preset"), text("profile")) {
        (Some(id), _) => Sound::Preset(Preset::ALL.into_iter().find(|preset| preset.id() == id)?),
        (None, Some(name)) if !name.is_empty() => Sound::Profile(name.to_owned()),
        _ => return None,
    };
    Some(DeviceRule { device, sound })
}

/// A bass or treble gain in decibels, or 0 dB with a warning when the stored value is not a
/// number. `Tone::new` clamps it into range.
pub fn read_tone<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    let gain = value.as_f64();
    if gain.is_none() {
        log::warn!(
            "settings: equalizer tone gain {value} is not a number, taking 0 dB; the stored value is replaced the next time settings are saved"
        );
    }
    Ok(gain.unwrap_or(0.))
}

/// The profile index an older Sonora stored: any number clamped at zero, and anything else as
/// zero, so a hand-edited mistake picks the first profile instead of failing the import.
pub fn read_index<'de, D: Deserializer<'de>>(deserializer: D) -> Result<usize, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    if !value.is_number() {
        log::warn!("settings: equalizer_profile {value} is not a number, taking the first");
    }
    Ok(value.as_f64().unwrap_or(0.).max(0.) as usize)
}

/// The file stem for a profile named `name`: the name with what no file system allows in a file
/// name replaced, and numbered while `taken` says the stem is in use.
fn free_stem(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let safe: String = name
        .chars()
        .map(|character| match character {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            character if character.is_control() => '_',
            character => character,
        })
        .collect();
    let safe = safe.trim().trim_end_matches('.');
    let safe = match safe.is_empty() {
        true => "profile",
        false => safe,
    };
    (1..)
        .map(|number| match number {
            1 => safe.to_owned(),
            number => format!("{safe} {number}"),
        })
        .find(|candidate| !taken(candidate))
        .unwrap_or_else(|| safe.to_owned())
}

fn profile_path(directory: &Path, stem: &str) -> std::path::PathBuf {
    directory.join(format!("{stem}.{PROFILE_EXTENSION}"))
}

/// Settles the device rules against the stored `profiles`: every rule under its output's current
/// key, one rule per device, none for a profile that is not stored, and the rule for every other
/// device last.
pub fn settle_rules(rules: &mut Vec<DeviceRule>, profiles: &[Profile]) {
    upgrade_rule_keys(rules);
    drop_stray_rules(rules, profiles);
}

/// Moves rules an older Sonora keyed by a sound server's bare sink name to the key the sink
/// goes by now, so they keep matching it.
fn upgrade_rule_keys(rules: &mut [DeviceRule]) {
    let mut upgraded = 0;
    for rule in rules {
        if let RuleDevice::Output(output) = &mut rule.device
            && let Some(id) = music::output::upgrade_output_key(&output.id)
        {
            output.id = id;
            upgraded += 1;
        }
    }
    if upgraded > 0 {
        log::info!(
            "settings: moved {upgraded} equalizer device rules to their output's current key; the old keys are dropped the next time settings are saved"
        );
    }
}

/// Keeps the first rule for each device, drops rules for a profile that is not stored, and
/// puts the rule for every other device last.
fn drop_stray_rules(rules: &mut Vec<DeviceRule>, profiles: &[Profile]) {
    let mut seen = HashSet::new();
    rules.retain(|rule| {
        if !seen.insert(rule.device.id().map(str::to_owned)) {
            log::warn!(
                "settings: a device has two equalizer rules, keeping the first; the second is dropped the next time settings are saved"
            );
            return false;
        }
        let Sound::Profile(name) = &rule.sound else {
            return true;
        };
        let stored = profiles.iter().any(|profile| profile.name == *name);
        if !stored {
            log::warn!(
                "settings: dropping an equalizer rule for {name:?}, which is no stored profile; it is gone the next time settings are saved"
            );
        }
        stored
    });
    rules.sort_by_key(|rule| rule.device == RuleDevice::Other);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_round_trip_through_their_folder() {
        let directory = tempfile::tempdir().unwrap();
        let mut bass = Profile::of(&Preset::Flat.curve());
        bass.name = "Bass/Boost".to_owned();
        let mut warm = Profile::of(&Preset::Flat.curve());
        warm.name = "warm".to_owned();
        let scratch = Profile::default();
        let mut files = ProfileFiles::default();
        files
            .sync(directory.path(), &[scratch, warm.clone(), bass])
            .unwrap();
        let warm_file = fs::read_to_string(directory.path().join("warm.json")).unwrap();
        assert!(!warm_file.contains("name"), "{warm_file}");
        assert!(directory.path().join("Bass_Boost.json").exists());

        let (loaded, _) = load_profiles(directory.path());
        let names: Vec<_> = loaded.iter().map(|profile| profile.name.as_str()).collect();
        assert_eq!(names, ["Bass/Boost", "warm"]);

        warm.name = "Warm".to_owned();
        files.sync(directory.path(), &[warm.clone()]).unwrap();
        let mut left: Vec<_> = fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["Warm.json"]);

        fs::write(directory.path().join("Bright.json"), "{ unreadable").unwrap();
        let mut bright = warm.clone();
        bright.name = "Bright".to_owned();
        files.sync(directory.path(), &[warm, bright]).unwrap();
        let kept = fs::read_to_string(directory.path().join("Bright.json")).unwrap();
        assert_eq!(kept, "{ unreadable");
        assert!(directory.path().join("Bright 2.json").exists());
    }
}
