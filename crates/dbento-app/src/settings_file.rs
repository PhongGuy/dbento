//! `settings.json` as several windows share it: this one's changes wait in memory as a patch,
//! and a save puts only that patch onto the file as it is by then.

use std::io;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Map, Value};

use crate::file_lock::WriteLock;
use crate::persist::{read_bytes, save_json};
use crate::settings::Settings;

type Fields = Map<String, Value>;

/// The settings file and what this window has not saved to it yet. Only `save` and `reread`
/// touch the disk or wait, so the main thread calls neither.
pub(crate) struct SettingsFile {
    path: PathBuf,
    other_writers: WriteLock,
    unsaved: Mutex<Unsaved>,
    // Held through each read and save; it counts them, which tells the later of two.
    disk: Mutex<u64>,
}

struct Unsaved {
    patch: Fields,
    // This window's settings as of the last change, for a file that is missing.
    memory: Settings,
    // Counts the changes; those up to `landed` need no save any more.
    generation: u64,
    landed: u64,
}

/// The settings as the file had them, for this window to show.
pub(crate) struct FromDisk {
    /// The file's settings, clamped.
    pub(crate) settings: Settings,
    /// Higher for a later look at the file.
    pub(crate) stamp: u64,
    generation: u64,
}

impl SettingsFile {
    /// The file at `path`, from which `memory` was loaded. A save waits up to `wait` for another
    /// process that writes the file.
    pub(crate) fn new(path: PathBuf, memory: Settings, wait: Duration) -> SettingsFile {
        SettingsFile {
            path,
            other_writers: WriteLock::new(wait),
            unsaved: Mutex::new(Unsaved {
                patch: Fields::new(),
                memory,
                generation: 0,
                landed: 0,
            }),
            disk: Mutex::new(0),
        }
    }

    /// Notes that this window's settings went from `before` to `after`.
    pub(crate) fn changed(&self, before: &Settings, after: &Settings) {
        self.note(difference(&fields(before), &fields(after)), after);
    }

    /// Notes a reset to `after`: every known setting is saved, even one that already had its
    /// default here, since another window may have changed it.
    pub(crate) fn reset(&self, after: &Settings) {
        self.note(fields(&Settings::default()), after);
    }

    fn note(&self, patch: Fields, after: &Settings) {
        let mut unsaved = lock(&self.unsaved);
        merge(&mut unsaved.patch, patch);
        unsaved.memory = after.clone();
        unsaved.generation += 1;
    }

    /// Whether every change is saved.
    pub(crate) fn settled(&self) -> bool {
        let unsaved = lock(&self.unsaved);
        unsaved.landed == unsaved.generation
    }

    /// Whether nothing was changed here since `read` was read, nor waits to be saved.
    pub(crate) fn is_current(&self, read: &FromDisk) -> bool {
        self.settled() && lock(&self.unsaved).generation == read.generation
    }

    /// Saves the waiting changes onto the file as it is now and gives back what it then holds;
    /// None when there is nothing to show. Changes that come to nothing are not written, and a
    /// missing file gets all of this window's settings.
    /// After an error the file is as it was, and the changes wait for the next save.
    pub(crate) fn save(&self) -> io::Result<Option<FromDisk>> {
        let mut stamp = lock(&self.disk);
        let (patch, memory, generation) = {
            let mut unsaved = lock(&self.unsaved);
            if unsaved.landed == unsaved.generation {
                return Ok(None);
            }
            let patch = std::mem::take(&mut unsaved.patch);
            (patch, unsaved.memory.clone(), unsaved.generation)
        };
        let written = self.write(&patch, &memory);
        let mut unsaved = lock(&self.unsaved);
        match written {
            Ok(written) => {
                unsaved.landed = generation;
                *stamp += 1;
                Ok(written.map(|settings| FromDisk {
                    settings,
                    stamp: *stamp,
                    generation,
                }))
            }
            Err(e) => {
                // Under what was changed meanwhile, which is newer.
                let newer = std::mem::replace(&mut unsaved.patch, patch);
                merge(&mut unsaved.patch, newer);
                Err(e)
            }
        }
    }

    fn write(&self, patch: &Fields, memory: &Settings) -> io::Result<Option<Settings>> {
        // From before the read until after the save, so no other window saves in between.
        let _held = self.other_writers.hold(&self.path);
        let mut file = match read_bytes(&self.path)? {
            Some(bytes) if patch.is_empty() => {
                return Ok(parse(&bytes).ok().map(|(_, settings)| settings.clamped()));
            }
            Some(bytes) => parse(&bytes)?.0,
            None => fields(memory),
        };
        merge(&mut file, patch.clone());
        let settings: Settings = serde_json::from_value(file.clone().into())?;
        save_json(&self.path, &file)?;
        Ok(Some(settings.clamped()))
    }

    /// What the file holds now; None while a change waits, or when there is no usable file.
    pub(crate) fn reread(&self) -> Option<FromDisk> {
        let mut stamp = lock(&self.disk);
        let generation = lock(&self.unsaved).generation;
        if !self.settled() {
            return None;
        }
        let (_, settings) = parse(&read_bytes(&self.path).ok()??).ok()?;
        *stamp += 1;
        Some(FromDisk {
            settings: settings.clamped(),
            stamp: *stamp,
            generation,
        })
    }
}

// The file's own fields and the settings they give. The error never quotes the file.
fn parse(bytes: &[u8]) -> io::Result<(Fields, Settings)> {
    let unusable = |_| io::Error::new(io::ErrorKind::InvalidData, "its content is not valid");
    let settings = serde_json::from_slice(bytes).map_err(unusable)?;
    Ok((serde_json::from_slice(bytes).map_err(unusable)?, settings))
}

fn fields(settings: &Settings) -> Fields {
    match serde_json::to_value(settings) {
        Ok(Value::Object(fields)) => fields,
        other => unreachable!("settings are a JSON object: {other:?}"),
    }
}

// The fields of `after` that `before` has otherwise, down to the ones inside an object.
fn difference(before: &Fields, after: &Fields) -> Fields {
    let mut patch = Fields::new();
    for (key, new) in after {
        match (before.get(key), new) {
            (Some(old), new) if old == new => {}
            (Some(Value::Object(old)), Value::Object(new)) => {
                patch.insert(key.clone(), difference(old, new).into());
            }
            _ => {
                patch.insert(key.clone(), new.clone());
            }
        }
    }
    patch
}

// Puts `patch` onto `onto`; fields it does not name stay, inside an object too.
fn merge(onto: &mut Fields, patch: Fields) {
    for (key, new) in patch {
        match (onto.get_mut(&key), new) {
            (Some(Value::Object(old)), Value::Object(new)) => merge(old, new),
            (_, new) => {
                onto.insert(key, new);
            }
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sized(size: u8) -> Settings {
        let mut s = Settings::default();
        s.ui_font.size = size;
        s
    }

    #[test]
    fn a_look_at_the_file_is_outdated_by_a_later_change_even_once_that_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        save_json(&path, &sized(13)).unwrap();
        let file = SettingsFile::new(path, sized(13), Duration::from_secs(30));
        let (first, second) = (file.reread().unwrap(), file.reread().unwrap());
        assert!(first.stamp < second.stamp);
        assert!(file.is_current(&first));
        file.changed(&sized(13), &sized(15));
        assert!(!file.is_current(&second), "a change waits");
        assert!(file.reread().is_none());
        let saved = file.save().unwrap().unwrap();
        assert_eq!(saved.settings.ui_font.size, 15);
        assert!(file.is_current(&saved) && !file.is_current(&second));
        assert!(file.save().unwrap().is_none(), "nothing left");
    }
}
