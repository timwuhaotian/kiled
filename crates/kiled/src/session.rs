//! What the next launch reopens: the folder, the open files with their cursors, and the
//! window's frame, in `~/Library/Application Support/kiled/session.toml` (DESIGN.md §7).

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use gpui::{Bounds, Pixels, WindowBounds, point, px, size};
use kiled_core::files;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowState {
    #[default]
    Windowed,
    Maximized,
    Fullscreen,
}

/// The window's frame; for maximized and full screen, the frame it returns to.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedWindow {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub state: WindowState,
}

impl SavedWindow {
    pub fn of(bounds: WindowBounds) -> Self {
        let (state, frame) = match bounds {
            WindowBounds::Windowed(frame) => (WindowState::Windowed, frame),
            WindowBounds::Maximized(frame) => (WindowState::Maximized, frame),
            WindowBounds::Fullscreen(frame) => (WindowState::Fullscreen, frame),
        };
        Self {
            x: f32::from(frame.origin.x),
            y: f32::from(frame.origin.y),
            width: f32::from(frame.size.width),
            height: f32::from(frame.size.height),
            state,
        }
    }

    pub fn bounds(self) -> WindowBounds {
        let frame = Bounds::new(
            point(px(self.x), px(self.y)),
            size(px(self.width), px(self.height)),
        );
        match self.state {
            WindowState::Windowed => WindowBounds::Windowed(frame),
            WindowState::Maximized => WindowBounds::Maximized(frame),
            WindowState::Fullscreen => WindowBounds::Fullscreen(frame),
        }
    }

    /// The frame, if it is a sane size and still on one of `displays` (a monitor may be gone).
    pub fn on_screen(self, displays: &[Bounds<Pixels>]) -> Option<WindowBounds> {
        let frame = self.bounds().get_bounds();
        let sane = [self.x, self.y, self.width, self.height]
            .iter()
            .all(|value| value.is_finite())
            && self.width >= 100.
            && self.height >= 100.;
        (sane && displays.iter().any(|display| display.intersects(&frame))).then(|| self.bounds())
    }
}

/// An open file and where its cursor was (1-based).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedFile {
    pub path: PathBuf,
    #[serde(default)]
    pub line: usize,
    #[serde(default)]
    pub column: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Session {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<PathBuf>,
    #[serde(default)]
    pub files: Vec<SavedFile>,
    /// Index of the active file; read only from sessions written before `active_path`.
    #[serde(default)]
    pub active: usize,
    /// The active file. Its index alone pointed at the wrong file once a file before it was
    /// gone at the next launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_path: Option<PathBuf>,
    #[serde(default = "shown")]
    pub sidebar: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<SavedWindow>,
}

fn shown() -> bool {
    true
}

impl Session {
    /// What of this session can be reopened: the folder and files still on disk, the
    /// sidebar as it was, and no window (that is opened before the session is). The active
    /// file is the saved active file, or the one nearest it when it is gone (the earlier on
    /// a tie). Also the folder and files that are gone, for a notice.
    pub fn restorable(&self) -> (Self, Vec<PathBuf>) {
        let active = self
            .active_path
            .as_ref()
            .and_then(|path| self.files.iter().position(|file| &file.path == path))
            .unwrap_or(self.active);
        let mut restored = Self {
            sidebar: self.sidebar,
            ..Self::default()
        };
        let mut missing = Vec::new();
        match &self.folder {
            Some(folder) if folder.is_dir() => restored.folder = Some(folder.clone()),
            Some(folder) => missing.push(folder.clone()),
            None => {}
        }
        let mut nearest: Option<(usize, usize)> = None;
        for (index, file) in self.files.iter().enumerate() {
            if !file.path.is_file() {
                missing.push(file.path.clone());
                continue;
            }
            let distance = index.abs_diff(active);
            if nearest.is_none_or(|(best, _)| distance < best) {
                nearest = Some((distance, restored.files.len()));
            }
            restored.files.push(file.clone());
        }
        restored.active = nearest.map_or(0, |(_, index)| index);
        restored.active_path = restored
            .files
            .get(restored.active)
            .map(|file| file.path.clone());
        (restored, missing)
    }
}

/// Where sessions live; `None` saves nothing (tests).
#[derive(Clone, Debug)]
pub struct Store {
    file: PathBuf,
}

impl Store {
    /// `~/Library/Application Support/kiled/session.toml`.
    pub fn standard() -> Option<Self> {
        let home = files::home()?;
        Some(Self::at(&home.join("Library/Application Support/kiled")))
    }

    pub fn at(dir: &Path) -> Self {
        Self {
            file: dir.join("session.toml"),
        }
    }

    /// The last session, if there is a readable one.
    ///
    /// # Errors
    /// If the file exists but can't be read or parsed; the message says which. One that
    /// can't be parsed is moved aside to `session.toml.bak` first (`session.toml.2.bak` and
    /// on when that is taken, so a later corrupt file doesn't replace an earlier one), so
    /// the new session doesn't overwrite it and it can still be looked at.
    pub fn load(&self) -> Result<Option<Session>, String> {
        match fs::read_to_string(&self.file) {
            Ok(text) => toml::from_str(&text).map(Some).map_err(|err| {
                let moved = self
                    .free_backup()
                    .and_then(|backup| fs::rename(&self.file, &backup).ok().map(|()| backup));
                match moved {
                    Some(backup) => format!(
                        "Can't restore the last session from {}: {err}. Kiled will start a new session; the old file was kept as {}.",
                        self.file.display(),
                        backup.display()
                    ),
                    None => format!(
                        "Can't restore the last session from {}: {err}. Kiled will start a new session.",
                        self.file.display()
                    ),
                }
            }),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(format!(
                "Can't restore the last session from {}: {err}. Check that the file is readable; Kiled will start a new session.",
                self.file.display()
            )),
        }
    }

    /// The first of `session.toml.bak`, `session.toml.2.bak`, … that doesn't exist yet;
    /// `None` once a hundred are taken.
    fn free_backup(&self) -> Option<PathBuf> {
        (1..=100)
            .map(|n| match n {
                1 => self.file.with_extension("toml.bak"),
                n => self.file.with_extension(format!("toml.{n}.bak")),
            })
            .find(|path| !path.exists())
    }

    /// Replaces the saved session; unchanged text isn't written again.
    ///
    /// # Errors
    /// If it can't be written.
    pub fn save(&self, session: &Session) -> io::Result<()> {
        let text = toml::to_string(session).map_err(io::Error::other)?;
        if fs::read_to_string(&self.file).is_ok_and(|old| old == text) {
            return Ok(());
        }
        if let Some(dir) = self.file.parent() {
            fs::create_dir_all(dir)?;
        }
        files::save(&self.file, &text).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_should_round_trip() {
        let dir = std::env::temp_dir().join(format!("kiled-session-{}", std::process::id()));
        let store = Store::at(&dir);
        let session = Session {
            folder: Some(PathBuf::from("/tmp/project")),
            files: vec![SavedFile {
                path: PathBuf::from("/tmp/project/src/main.rs"),
                line: 12,
                column: 5,
            }],
            active: 0,
            active_path: Some(PathBuf::from("/tmp/project/src/main.rs")),
            sidebar: false,
            window: Some(SavedWindow {
                x: 10.,
                y: 20.,
                width: 900.,
                height: 600.,
                state: WindowState::Windowed,
            }),
        };
        store.save(&session).unwrap();
        assert_eq!(store.load().unwrap(), Some(session));
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kiled-session-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn saved(path: PathBuf) -> SavedFile {
        SavedFile {
            path,
            line: 1,
            column: 1,
        }
    }

    #[test]
    fn restore_should_activate_saved_path_after_missing_file() {
        let dir = scratch("restore");
        for name in ["b.rs", "c.rs"] {
            fs::write(dir.join(name), "").unwrap();
        }
        let session = Session {
            folder: Some(dir.join("gone")),
            files: ["a.rs", "b.rs", "c.rs"]
                .map(|name| saved(dir.join(name)))
                .to_vec(),
            // An index alone would now point at c.rs.
            active: 1,
            active_path: Some(dir.join("b.rs")),
            ..Session::default()
        };
        let (restored, missing) = session.restorable();
        assert_eq!(
            (
                restored.files[restored.active].path.clone(),
                restored.folder,
                missing
            ),
            (
                dir.join("b.rs"),
                None,
                vec![dir.join("gone"), dir.join("a.rs")]
            )
        );
    }

    #[test]
    fn restore_should_fall_back_to_the_nearest_file_and_read_old_sessions() {
        let dir = scratch("nearest");
        for name in ["a.rs", "d.rs"] {
            fs::write(dir.join(name), "").unwrap();
        }
        // Written before `active_path`: the index is all there is, and c.rs is gone.
        let old = format!(
            "active = 2\nsidebar = true\n{}",
            ["a.rs", "b.rs", "c.rs", "d.rs"]
                .map(|name| format!("[[files]]\npath = {:?}\n", dir.join(name)))
                .concat()
        );
        let session: Session = toml::from_str(&old).unwrap();
        let (restored, _) = session.restorable();
        assert_eq!(restored.files[restored.active].path, dir.join("d.rs"));
    }

    #[test]
    fn a_corrupt_session_should_be_kept_as_bak() {
        let dir = scratch("corrupt");
        let store = Store::at(&dir);
        fs::write(dir.join("session.toml"), "files = [").unwrap();
        let loaded = store.load();
        assert_eq!(
            (
                loaded.is_err(),
                dir.join("session.toml").exists(),
                fs::read_to_string(dir.join("session.toml.bak")).unwrap()
            ),
            (true, false, "files = [".to_owned())
        );
    }

    #[test]
    fn a_second_corrupt_session_should_not_replace_the_first_bak() {
        let dir = scratch("corrupt-twice");
        let store = Store::at(&dir);
        fs::write(dir.join("session.toml"), "first = [").unwrap();
        let _ = store.load();
        fs::write(dir.join("session.toml"), "second = [").unwrap();
        let loaded = store.load();
        assert_eq!(
            (
                loaded.is_err(),
                fs::read_to_string(dir.join("session.toml.bak")).unwrap(),
                fs::read_to_string(dir.join("session.toml.2.bak")).unwrap()
            ),
            (true, "first = [".to_owned(), "second = [".to_owned())
        );
    }

    #[test]
    fn a_window_off_every_display_should_not_be_restored() {
        let frame = SavedWindow {
            x: 5000.,
            y: 5000.,
            width: 800.,
            height: 600.,
            state: WindowState::Windowed,
        };
        let display = Bounds::new(point(px(0.), px(0.)), size(px(1440.), px(900.)));
        assert_eq!(frame.on_screen(&[display]), None);
    }
}
