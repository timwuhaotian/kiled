//! Applies `config.toml` and `keymap.toml`; re-applied when either file changes. The
//! Settings window writes `config.toml` through [`write_setting`].

use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::LazyLock,
    time::SystemTime,
};

use gpui::{App, AppContext as _, Global, SharedString};
use kiled_core::files;

use crate::{
    context_menu, editor, file_tree, find, keymap, picker, settings,
    settings::{Settings, config_dir},
    settings_window, text_field,
    theme::Theme,
    update_window,
};

/// Modification times of both files; a change triggers a reload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stamp {
    settings: Option<SystemTime>,
    keymap: Option<SystemTime>,
}

/// Why there is no config folder: [`config_dir`] has nothing to go on.
const NO_HOME: &str = "Can't determine the config folder because HOME is not set.";

fn file(name: &str) -> Option<PathBuf> {
    config_dir().map(|dir| dir.join(name))
}

/// [`file`], with the reason there is none.
fn existing_path(name: &str) -> Result<PathBuf, String> {
    file(name).ok_or_else(|| NO_HOME.to_owned())
}

fn modified(name: &str) -> Option<SystemTime> {
    file(name)
        .and_then(|path| fs::metadata(path).ok())
        .and_then(|meta| meta.modified().ok())
}

pub fn stamp() -> Stamp {
    Stamp {
        settings: modified("config.toml"),
        keymap: modified("keymap.toml"),
    }
}

/// What the last [`apply`] made of the files, so drawing and opening the picker don't read
/// `keymap.toml` from disk again.
struct Applied {
    /// The resolved shortcuts, user entries over the defaults.
    keymap: Vec<(String, keymap::Command)>,
    /// The problems it reported, so a window can tell them from its other notices.
    notices: Vec<SharedString>,
}

impl Global for Applied {}

/// The shortcuts in effect: as of the last [`apply`], or the defaults before any.
pub fn keymap_table(cx: &App) -> &[(String, keymap::Command)] {
    static DEFAULTS: LazyLock<Vec<(String, keymap::Command)>> =
        LazyLock::new(|| keymap::resolve(None).0);
    cx.try_global::<Applied>()
        .map_or(DEFAULTS.as_slice(), |applied| applied.keymap.as_slice())
}

/// Installs `keymap` as the shortcuts the last [`apply`] resolved, with no notices, so a test
/// can see what reads them without writing a `keymap.toml`.
#[cfg(test)]
pub fn set_applied_for_test(keymap: Vec<(String, keymap::Command)>, cx: &mut App) {
    cx.set_global(Applied {
        keymap,
        notices: Vec::new(),
    });
}

/// Whether `notice` is one of the problems the last [`apply`] reported.
pub fn is_config_notice(notice: &str, cx: &App) -> bool {
    cx.try_global::<Applied>()
        .is_some_and(|applied| applied.notices.iter().any(|own| own == notice))
}

/// Reads `path`; a missing file is `Ok(None)`.
fn read_path(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Reads `name` from the config directory; a missing file is `Ok(None)`.
fn load(name: &str) -> Result<Option<String>, String> {
    file(name)
        .map_or(Ok(None), |path| read_path(&path))
        .map_err(|err| format!("Can't read {name}: {err}"))
}

/// Reads `name`, reporting a failure as a notice.
fn read(name: &str, notices: &mut Vec<SharedString>) -> Option<String> {
    load(name).unwrap_or_else(|err| {
        notices.push(err.into());
        None
    })
}

/// What `config.toml` holds over the defaults; unlike the global, without the zoom.
///
/// # Errors
/// If the file can't be read or doesn't parse.
pub fn read_settings() -> Result<Settings, String> {
    match load("config.toml")? {
        Some(text) => Settings::parse(&text).map_err(|err| format!("Invalid config.toml: {err}")),
        None => Ok(Settings::default()),
    }
}

/// Sets one key in `config.toml`, keeping the rest of the file, and returns what the file
/// now holds. Nothing is written if the result would not parse.
///
/// # Errors
/// If the file can't be read or written, or the new value is invalid.
pub fn write_setting(key: &str, value: &toml::Value) -> Result<Settings, String> {
    let path = existing_path("config.toml")?;
    edit_settings_at(&path, |text| settings::set_key(text, key, value))
        .map_err(|err| format!("Can't update config.toml: {err}"))
}

/// Removes `key` from `config.toml`, so its default applies again.
///
/// # Errors
/// If the file can't be read or written.
pub fn unset_setting(key: &str) -> Result<Settings, String> {
    let path = existing_path("config.toml")?;
    edit_settings_at(&path, |text| settings::unset_key(text, key))
        .map_err(|err| format!("Can't update config.toml: {err}"))
}

fn edit_settings_at(path: &Path, edit: impl FnOnce(&str) -> String) -> Result<Settings, String> {
    let current = read_path(path).map_err(|err| err.to_string())?;
    let text = edit(&current.unwrap_or_default());
    let parsed = Settings::parse(&text)?;
    path.parent()
        .map_or(Ok(()), fs::create_dir_all)
        // Saved as any file is: whole or not at all, and a symlink into dotfiles stays one.
        .and_then(|()| files::save(path, &text))
        .map_err(|err| err.to_string())?;
    Ok(parsed)
}

/// Applies both files and returns problems to show the user. An invalid `config.toml`
/// keeps the settings already in effect; invalid keymap entries are skipped one by one.
pub fn apply(cx: &mut App) -> Vec<SharedString> {
    let mut notices = Vec::new();
    match read("config.toml", &mut notices) {
        Some(text) => match Settings::parse(&text) {
            Ok(settings) => {
                notices.extend(unknown_key_notices(&text));
                cx.set_global(settings);
            }
            Err(err) => notices.push(format!("Invalid config.toml: {err}").into()),
        },
        None => cx.set_global(Settings::default()),
    }
    if !cx.has_global::<Settings>() {
        cx.set_global(Settings::default());
    }
    let settings = cx.global::<Settings>();
    cx.set_global(Theme::named(settings.theme).with_sidebar_opacity(settings.sidebar_opacity));
    let user_keymap = read("keymap.toml", &mut notices);
    let (table, errors) = keymap::resolve(user_keymap.as_deref());
    notices.extend(errors.into_iter().map(|err| {
        if err.key == "keymap.toml" {
            SharedString::from(format!(
                "Invalid keymap.toml: {}. Using default shortcuts.",
                err.reason
            ))
        } else {
            SharedString::from(format!(
                "Skipped keymap.toml binding {}: {}. Fix or remove the entry.",
                err.key, err.reason
            ))
        }
    }));
    cx.clear_key_bindings();
    // The fixed keys of lists and fields go last: within one context they win.
    cx.bind_keys(
        keymap::bindings(&table)
            .into_iter()
            .chain(editor::bindings())
            .chain(find::bindings())
            .chain(picker::bindings())
            .chain(file_tree::bindings())
            .chain(text_field::bindings())
            .chain(settings_window::bindings())
            .chain(update_window::bindings())
            .chain(context_menu::bindings()),
    );
    cx.set_global(Applied {
        keymap: table,
        notices: notices.clone(),
    });
    // A menu shows the keys bound when it was set, so it is set again with these.
    cx.set_menus(crate::menus(cx));
    notices
}

/// One notice per key in `config.toml` that no setting reads; the other keys still apply.
fn unknown_key_notices(text: &str) -> impl Iterator<Item = SharedString> {
    Settings::unknown_keys(text).into_iter().map(|key| {
        SharedString::from(format!(
            "Ignored unknown config.toml key {key}. Check its spelling or remove it."
        ))
    })
}

/// `keymap.toml`'s text, if there is one.
pub fn read_keymap() -> Result<Option<String>, String> {
    load("keymap.toml")
}

/// Rewrites `keymap.toml` with `edit` applied to its text — the template if there is no file
/// yet — and saves it as `config.toml` is saved.
///
/// # Errors
/// If the file can't be created or written, or the edit would add an invalid binding.
pub fn update_keymap(edit: impl FnOnce(&str) -> String) -> Result<(), String> {
    let path = existing_path("keymap.toml")?;
    update_keymap_at(&path, edit).map_err(|err| format!("Can't update keymap.toml: {err}"))
}

/// Nothing is written if the edit adds a problem the file didn't have; problems the user
/// already wrote stay theirs to fix and don't block the edit.
fn update_keymap_at(path: &Path, edit: impl FnOnce(&str) -> String) -> Result<(), String> {
    let current = read_path(path).map_err(|err| err.to_string())?;
    let before = current.as_deref().unwrap_or(keymap::TEMPLATE);
    let text = edit(before);
    let (_, known) = keymap::resolve(Some(before));
    let (_, errors) = keymap::resolve(Some(&text));
    if let Some(new) = errors.iter().find(|err| !known.contains(err)) {
        return Err(format!("{}: {}", new.key, new.reason));
    }
    path.parent()
        .map_or(Ok(()), fs::create_dir_all)
        // Saved as any file is: whole or not at all, and a symlink into dotfiles stays one.
        .and_then(|()| files::save(path, &text))
        .map(drop)
        .map_err(|err| err.to_string())
}

/// The path of `keymap.toml`, written first as a commented template if there is none.
///
/// # Errors
/// If the file can't be written.
pub fn keymap_file() -> Result<PathBuf, String> {
    file_creating("keymap.toml")
}

/// The path of `name` in the config folder, created first if there is none: `keymap.toml`
/// as its commented template, anything else empty. For opening a config file to edit.
///
/// # Errors
/// If HOME is not set or the file can't be written.
pub fn file_creating(name: &str) -> Result<PathBuf, String> {
    let path = existing_path(name)?;
    create_at(&path, template(name)).map_err(|err| format!("Can't create {name}: {err}"))?;
    Ok(path)
}

/// What a new `name` starts as.
fn template(name: &str) -> &'static str {
    if name == "keymap.toml" {
        keymap::TEMPLATE
    } else {
        ""
    }
}

/// Writes `text` to `path`, making its folder, unless a file is there already.
fn create_at(path: &Path, text: &str) -> io::Result<()> {
    path.parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| write_new(path, text))
}

/// Writes `text` to `path` unless something is there already: checking first and then
/// writing could overwrite a file that appeared in between.
fn write_new(path: &Path, text: &str) -> io::Result<()> {
    use io::Write as _;
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => file.write_all(text.as_bytes()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

/// Opens the config folder in Finder.
///
/// # Errors
/// If the folder can't be created.
pub fn reveal_folder(cx: &App) -> Result<(), String> {
    let dir = config_dir().ok_or(NO_HOME)?;
    fs::create_dir_all(&dir)
        .map_err(|err| format!("Can't create config folder {}: {err}", dir.display()))?;
    let mut open = Command::new("/usr/bin/open")
        .arg(&dir)
        .spawn()
        .map_err(|err| format!("Can't show config folder in Finder: {err}"))?;
    cx.background_spawn(async move {
        let _ = open.wait();
    })
    .detach();
    Ok(())
}

#[cfg(test)]
mod tests {
    use gpui::px;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kiled-config-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("config.toml")
    }

    #[test]
    fn edit_settings_should_create_the_file_and_return_what_it_holds() {
        let path = scratch("create");
        let settings = edit_settings_at(&path, |text| {
            settings::set_key(text, "font_size", &15.0.into())
        })
        .unwrap();
        assert_eq!(
            (settings.font_size, fs::read_to_string(&path).unwrap()),
            (px(15.), "font_size = 15.0\n".to_owned())
        );
    }

    #[test]
    fn edit_settings_should_leave_the_file_alone_when_the_value_is_invalid() {
        let path = scratch("invalid");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "# mine\nfont_size = 13.0\n").unwrap();
        assert!(
            edit_settings_at(&path, |text| settings::set_key(
                text,
                "font_size",
                &400.0.into()
            ))
            .is_err()
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# mine\nfont_size = 13.0\n"
        );
    }

    #[test]
    fn update_keymap_should_start_from_the_template_and_keep_the_comments() {
        let path = scratch("keymap-new").with_file_name("keymap.toml");
        update_keymap_at(&path, |text| {
            keymap::rebind(text, keymap::Command::ToggleSidebar, "cmd-shift-b")
        })
        .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(keymap::TEMPLATE), "{text}");
        let (table, errors) = keymap::resolve(Some(&text));
        assert_eq!(
            (
                errors,
                keymap::keys_for(&table, keymap::Command::ToggleSidebar)
            ),
            (vec![], vec!["cmd-shift-b"])
        );
    }

    #[test]
    fn update_keymap_should_refuse_an_invalid_binding_and_leave_the_file_alone() {
        let path = scratch("keymap-invalid").with_file_name("keymap.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "# mine\n").unwrap();
        let result = update_keymap_at(&path, |text| {
            format!("{text}\"cmd-k\" = \"no-such-command\"\n")
        });
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "# mine\n");
    }

    #[test]
    fn update_keymap_should_not_be_blocked_by_a_problem_already_in_the_file() {
        let path = scratch("keymap-old-error").with_file_name("keymap.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let broken = "\"cmd-k\" = \"no-such-command\"\n";
        fs::write(&path, broken).unwrap();
        update_keymap_at(&path, |text| {
            keymap::rebind(text, keymap::Command::ToggleSidebar, "cmd-shift-b")
        })
        .unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("cmd-shift-b"));
    }

    #[test]
    fn write_new_should_keep_a_file_that_is_already_there() {
        let path = scratch("write-new").with_file_name("keymap.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        write_new(&path, "first").unwrap();
        write_new(&path, "second").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "first");
    }

    #[test]
    fn create_at_should_write_the_template_once_and_keep_a_file_already_there() {
        let keymap = scratch("create-at").with_file_name("keymap.toml");
        let other = keymap.with_file_name("other.toml");
        create_at(&keymap, template("keymap.toml")).unwrap();
        create_at(&other, template("other.toml")).unwrap();
        let empty = fs::read_to_string(&other).unwrap();
        fs::write(&other, "# mine\n").unwrap();
        create_at(&other, template("other.toml")).unwrap();
        assert_eq!(
            [
                fs::read_to_string(&keymap).unwrap(),
                empty,
                fs::read_to_string(&other).unwrap()
            ],
            [keymap::TEMPLATE, "", "# mine\n"]
        );
    }

    #[gpui::test]
    fn keymap_table_should_be_what_was_applied(cx: &mut gpui::TestAppContext) {
        let applied = vec![("cmd-shift-b".to_owned(), keymap::Command::ToggleSidebar)];
        cx.update(|cx| {
            set_applied_for_test(applied.clone(), cx);
            assert_eq!(keymap_table(cx), applied.as_slice());
        });
    }

    #[test]
    fn each_unknown_config_key_should_get_a_notice() {
        let notices: Vec<_> =
            unknown_key_notices("fontsize = 15.0\ntheme = \"dusk\"\nzoom = 2\n").collect();
        assert_eq!(
            notices,
            [
                SharedString::from(
                    "Ignored unknown config.toml key fontsize. Check its spelling or remove it."
                ),
                SharedString::from(
                    "Ignored unknown config.toml key zoom. Check its spelling or remove it."
                ),
            ]
        );
    }
}
