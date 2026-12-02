//! `~/.config/kiled/config.toml` (DESIGN.md §9).

use std::{
    borrow::Cow,
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use gpui::{Global, Pixels, SharedString, px};
use kiled_core::text::Indent;
use serde::Deserialize;
use toml_edit::{Decor, DocumentMut, Item, Table};

use crate::theme::ThemeName;

/// User settings; every key is optional in the file.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub theme: ThemeName,
    pub font_family: SharedString,
    pub font_size: Pixels,
    /// Indentation for files that don't show their own (new files, unindented ones).
    pub tab_size: usize,
    pub insert_spaces: bool,
    pub cursor_blink: bool,
    /// The sidebar background's opacity, 0–1, over the blurred desktop. `None`: the theme's.
    pub sidebar_opacity: Option<f32>,
    /// Check for, download and install updates without being asked (DESIGN.md §13).
    pub auto_update: bool,
    /// `[servers]`: a language server's command, replacing the default; an empty one turns
    /// that server off.
    pub servers: BTreeMap<String, Vec<String>>,
}

impl Global for Settings {}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: ThemeName::default(),
            font_family: "Menlo".into(),
            font_size: px(13.),
            tab_size: 4,
            insert_spaces: true,
            cursor_blink: true,
            sidebar_opacity: None,
            auto_update: true,
            servers: BTreeMap::new(),
        }
    }
}

/// Unknown keys are ignored, not rejected: one misspelt key must not void the rest of the
/// file. [`Settings::unknown_keys`] names them so the user hears about it.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SettingsFile {
    theme: Option<ThemeName>,
    font_family: Option<String>,
    font_size: Option<f32>,
    tab_size: Option<usize>,
    insert_spaces: Option<bool>,
    cursor_blink: Option<bool>,
    sidebar_opacity: Option<f32>,
    auto_update: Option<bool>,
    servers: BTreeMap<String, Vec<String>>,
}

/// The keys [`SettingsFile`] reads.
const KEYS: [&str; 9] = [
    "theme",
    "font_family",
    "font_size",
    "tab_size",
    "insert_spaces",
    "cursor_blink",
    "sidebar_opacity",
    "auto_update",
    "servers",
];

impl Settings {
    /// Parses `text` over the defaults.
    ///
    /// # Errors
    /// On invalid TOML or out-of-range values. Unknown keys are ignored; see
    /// [`Self::unknown_keys`].
    pub fn parse(text: &str) -> Result<Self, String> {
        let file: SettingsFile = toml::from_str(text).map_err(|err| err.to_string())?;
        let defaults = Self::default();
        let font_size = match file.font_size {
            Some(size) if (6.0..=72.0).contains(&size) => px(size),
            Some(size) => {
                return Err(format!("font_size must be between 6 and 72 (found {size})"));
            }
            None => defaults.font_size,
        };
        let tab_size = match file.tab_size {
            Some(size) if (1..=16).contains(&size) => size,
            Some(size) => {
                return Err(format!("tab_size must be between 1 and 16 (found {size})"));
            }
            None => defaults.tab_size,
        };
        let sidebar_opacity = match file.sidebar_opacity {
            Some(opacity) if (0.0..=1.0).contains(&opacity) => Some(opacity),
            Some(opacity) => {
                return Err(format!(
                    "sidebar_opacity must be between 0 and 1 (found {opacity})"
                ));
            }
            None => None,
        };
        Ok(Self {
            theme: file.theme.unwrap_or(defaults.theme),
            font_family: file.font_family.map_or(defaults.font_family, Into::into),
            font_size,
            tab_size,
            insert_spaces: file.insert_spaces.unwrap_or(defaults.insert_spaces),
            cursor_blink: file.cursor_blink.unwrap_or(defaults.cursor_blink),
            sidebar_opacity,
            auto_update: file.auto_update.unwrap_or(defaults.auto_update),
            servers: file.servers,
        })
    }

    /// The top-level keys of `text` that no setting reads, such as a misspelt
    /// `fontsize`. Empty if `text` isn't valid TOML ([`Self::parse`] reports that).
    pub fn unknown_keys(text: &str) -> Vec<String> {
        text.parse::<toml::Table>()
            .map(|table| {
                table
                    .keys()
                    .filter(|key| !KEYS.contains(&key.as_str()))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Indentation for files that don't show their own.
    pub fn indent(&self) -> Indent {
        Indent {
            tabs: !self.insert_spaces,
            width: self.tab_size,
        }
    }
}

/// `path` with `$HOME` written as `~`, for showing.
pub fn abbreviate_home(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home
        .as_deref()
        .and_then(|home| path.strip_prefix(home).ok())
    {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// A typed path with a leading `~` as `$HOME`.
pub fn expand_home(text: &str) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match (home, text.strip_prefix('~')) {
        (Some(home), Some(rest)) if rest.is_empty() || rest.starts_with('/') => {
            home.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(text),
    }
}

/// `text` with the top-level `key = value`: an existing assignment's value replaced (its
/// trailing comment kept), else one added after the other top-level keys, or after the
/// comments heading a file that has none yet. Edited as a TOML
/// document, not line by line, so comments, line endings, multi-line values and a `[` inside
/// a string all survive. `text` that isn't valid TOML is returned unchanged.
pub fn set_key(text: &str, key: &str, value: &toml::Value) -> String {
    let Ok(mut value) = value.to_string().parse::<toml_edit::Value>() else {
        return text.to_owned();
    };
    edit_document(text, |doc| {
        let root = doc.as_table_mut();
        // Assigned in place: `Table::insert` would also replace the key, and with it the
        // comments above the line, which toml_edit keeps on the key.
        if let Some(item) = root.get_mut(key) {
            if let Some(old) = item.as_value() {
                *value.decor_mut() = old.decor().clone();
            }
            *item = Item::Value(value);
        } else {
            let first = !root
                .iter()
                .any(|(_, item)| item.is_value() || item.as_table().is_some_and(Table::is_dotted));
            root.insert(key, Item::Value(value));
            if first {
                below_heading(doc, key);
            }
        }
    })
}

/// Moves the comments heading a file without top-level keys above the newly added `key`,
/// which would otherwise print above them. `toml_edit` keeps them as the document's trailing
/// text when there is no table, else in the first table's prefix: there only the part up to
/// its last blank line moves, since comments right above a header are that table's.
fn below_heading(doc: &mut DocumentMut, key: &str) {
    let heading = if let Some(table) = first_table(doc.as_table_mut()) {
        let prefix = table
            .decor()
            .prefix()
            .and_then(|prefix| prefix.as_str())
            .unwrap_or_default()
            .to_owned();
        let Some(end) = prefix.rfind("\n\n").map(|at| at + 2) else {
            return;
        };
        table.decor_mut().set_prefix(&prefix[end..]);
        prefix[..end].to_owned()
    } else {
        let trailing = doc.trailing().as_str().unwrap_or_default().to_owned();
        doc.set_trailing("");
        trailing
    };
    if let Some(mut key) = doc.as_table_mut().key_mut(key) {
        key.leaf_decor_mut().set_prefix(heading);
    }
}

/// `text` without the top-level assignment of `key`, so the default applies again. The
/// comments and blank lines above it move to whatever follows. `text` that isn't valid TOML
/// is returned unchanged.
pub fn unset_key(text: &str, key: &str) -> String {
    edit_document(text, |doc| {
        let root = doc.as_table_mut();
        if !root.get(key).is_some_and(Item::is_value) {
            return;
        }
        let prefix = root
            .key(key)
            .and_then(|key| key.leaf_decor().prefix())
            .and_then(|prefix| prefix.as_str())
            .unwrap_or_default()
            .to_owned();
        // The next top-level line: a key, or a dotted `a.b = 1` (a table in `toml_edit`).
        let next = root
            .iter()
            .skip_while(|(other, _)| *other != key)
            .skip(1)
            .find(|(_, item)| item.is_value() || item.as_table().is_some_and(Table::is_dotted))
            .map(|(next, _)| next.to_owned());
        root.remove(key);
        if prefix.is_empty() {
            return;
        }
        if next.is_some_and(|next| prepend_to_line(root, &next, &prefix)) {
            return;
        }
        if let Some(table) = first_table(root) {
            prepend(table.decor_mut(), &prefix);
        } else {
            let trailing = doc.trailing().as_str().unwrap_or_default();
            doc.set_trailing(format!("{prefix}{trailing}"));
        }
    })
}

/// Parses `text`, applies `edit` and prints it again. `toml_edit` writes a bare LF after each
/// line it prints, so the file is edited with LF and given one line ending throughout: CRLF if
/// most of its lines end in CRLF, else LF. A file mixing both comes out in one of them.
fn edit_document(text: &str, edit: impl FnOnce(&mut DocumentMut)) -> String {
    let crlf = text.matches("\r\n").count() * 2 > text.matches('\n').count();
    let source = if text.contains("\r\n") {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(text)
    };
    let Ok(mut doc) = source.parse::<DocumentMut>() else {
        return text.to_owned();
    };
    edit(&mut doc);
    let out = doc.to_string();
    if crlf { out.replace('\n', "\r\n") } else { out }
}

/// The first `[table]` or `[[array]]` header of `root` in the file, nested ones included:
/// `[a.b]` alone makes `a` an implicit table, which has no header of its own.
fn first_table(root: &mut Table) -> Option<&mut Table> {
    let first = header_positions(root).min()?;
    table_at(root, first)
}

fn headers(table: &Table) -> impl Iterator<Item = &Table> {
    table.iter().flat_map(|(_, item)| match item {
        Item::Table(table) => vec![table],
        Item::ArrayOfTables(array) => array.iter().collect(),
        _ => Vec::new(),
    })
}

fn header_positions(table: &Table) -> Box<dyn Iterator<Item = isize> + '_> {
    Box::new(headers(table).flat_map(|table| {
        let own = (!table.is_implicit() && !table.is_dotted())
            .then(|| table.position())
            .flatten();
        own.into_iter().chain(header_positions(table))
    }))
}

fn table_at(table: &mut Table, position: isize) -> Option<&mut Table> {
    let children = table.iter_mut().flat_map(|(_, item)| match item {
        Item::Table(table) => vec![table],
        Item::ArrayOfTables(array) => array.iter_mut().collect(),
        _ => Vec::new(),
    });
    for child in children {
        if !child.is_implicit() && !child.is_dotted() && child.position() == Some(position) {
            return Some(child);
        }
        if let Some(found) = table_at(child, position) {
            return Some(found);
        }
    }
    None
}

/// Puts `text` above the line that starts `key` in `table`: a dotted `a.b = 1` keeps the
/// comments above it on its innermost key. False if `table` has no `key`.
fn prepend_to_line(table: &mut Table, key: &str, text: &str) -> bool {
    let inner = table
        .get(key)
        .and_then(Item::as_table)
        .filter(|inner| inner.is_dotted())
        .and_then(|inner| inner.iter().next())
        .map(|(inner, _)| inner.to_owned());
    match inner {
        Some(inner) => table
            .get_mut(key)
            .and_then(Item::as_table_mut)
            .is_some_and(|table| prepend_to_line(table, &inner, text)),
        None => table.key_mut(key).is_some_and(|mut key| {
            prepend(key.leaf_decor_mut(), text);
            true
        }),
    }
}

fn prepend(decor: &mut Decor, text: &str) {
    let old = decor
        .prefix()
        .and_then(|prefix| prefix.as_str())
        .unwrap_or_default();
    decor.set_prefix(format!("{text}{old}"));
}

/// `$XDG_CONFIG_HOME/kiled`, else `~/.config/kiled`.
pub fn config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|dir| dir.join("kiled"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_leading_tilde_should_be_home() {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert_eq!(
            [
                expand_home("~/.npmrc"),
                expand_home("~"),
                expand_home("~nobody/x"),
                expand_home("/etc/hosts")
            ],
            [
                home.join(".npmrc"),
                home,
                PathBuf::from("~nobody/x"),
                PathBuf::from("/etc/hosts")
            ]
        );
    }

    #[test]
    fn parse_should_keep_defaults_for_missing_keys() {
        assert_eq!(Settings::parse("").unwrap(), Settings::default());
    }

    #[test]
    fn an_unknown_key_should_be_named_and_the_other_settings_still_apply() {
        let text = "fontsize = 15.0\ntab_size = 2\n[servers]\ntaplo = []\n";
        let settings = Settings::parse(text).unwrap();
        assert_eq!(
            (
                Settings::unknown_keys(text),
                settings.tab_size,
                settings.servers.len()
            ),
            (vec!["fontsize".to_owned()], 2, 1)
        );
    }

    #[test]
    fn every_setting_should_be_a_known_key() {
        let text = "theme = \"paper\"\nfont_family = \"Menlo\"\nfont_size = 13.0\n\
            tab_size = 4\ninsert_spaces = true\ncursor_blink = true\nsidebar_opacity = 0.5\n\
            auto_update = true\n[servers]\n";
        assert_eq!(Settings::unknown_keys(text), Vec::<String>::new());
    }

    #[test]
    fn parse_should_reject_absurd_values() {
        assert_eq!(
            Settings::parse("font_size = 400.0").unwrap_err(),
            "font_size must be between 6 and 72 (found 400)"
        );
        assert_eq!(
            Settings::parse("tab_size = 0").unwrap_err(),
            "tab_size must be between 1 and 16 (found 0)"
        );
        assert_eq!(
            Settings::parse("sidebar_opacity = 2.0").unwrap_err(),
            "sidebar_opacity must be between 0 and 1 (found 2)"
        );
    }

    #[test]
    fn auto_update_should_default_to_on() {
        assert!(Settings::parse("").unwrap().auto_update);
        assert!(!Settings::parse("auto_update = false").unwrap().auto_update);
    }

    #[test]
    fn parse_should_read_the_servers_table() {
        let settings = Settings::parse(
            "theme = \"paper\"\n[servers]\nrust-analyzer = [\"/opt/ra\"]\ntaplo = []\n",
        )
        .unwrap();
        assert_eq!(
            (
                settings.theme,
                settings.servers.get("rust-analyzer").cloned(),
                settings.servers.get("taplo").map(Vec::len)
            ),
            (ThemeName::Paper, Some(vec!["/opt/ra".to_owned()]), Some(0))
        );
    }

    #[test]
    fn set_key_should_replace_the_line_and_keep_comments() {
        let text = "# mine\nfont_size = 13.0 # big\ncursor_blink = false\n";
        assert_eq!(
            set_key(text, "font_size", &toml::Value::Float(15.)),
            "# mine\nfont_size = 15.0 # big\ncursor_blink = false\n"
        );
    }

    #[test]
    fn set_key_should_add_a_missing_key_above_the_first_table() {
        let text = "theme = \"dusk\"\n\n[servers]\ntaplo = []\n";
        let written = set_key(text, "font_size", &toml::Value::Float(14.));
        assert_eq!(
            Settings::parse(&written).unwrap().font_size,
            px(14.),
            "{written}"
        );
    }

    #[test]
    fn set_key_should_not_match_a_longer_key() {
        assert_eq!(
            set_key("cursor_blinking = 1\n", "cursor_blink", &true.into()),
            "cursor_blinking = 1\ncursor_blink = true\n"
        );
    }

    #[test]
    fn unset_key_should_drop_the_assignment_and_keep_the_rest() {
        assert_eq!(
            unset_key(
                "# mine\nsidebar_opacity = 0.5\ntheme = \"dusk\"",
                "sidebar_opacity"
            ),
            "# mine\ntheme = \"dusk\"\n"
        );
    }

    #[test]
    fn set_key_should_keep_crlf_line_endings() {
        let text = "# mine\r\nfont_size = 13.0\r\n\r\n[servers]\r\ntaplo = []\r\n";
        assert_eq!(
            set_key(text, "font_size", &toml::Value::Float(15.)),
            "# mine\r\nfont_size = 15.0\r\n\r\n[servers]\r\ntaplo = []\r\n"
        );
        assert_eq!(
            set_key(text, "theme", &"paper".into()),
            "# mine\r\nfont_size = 13.0\r\ntheme = \"paper\"\r\n\r\n[servers]\r\ntaplo = []\r\n"
        );
    }

    #[test]
    fn set_key_should_replace_a_multi_line_value_whole() {
        let text = "font_family = \"\"\"\nMenlo\n\"\"\"\ntab_size = 2\n";
        let written = set_key(text, "font_family", &"Monaco".into());
        assert_eq!(written, "font_family = \"Monaco\"\ntab_size = 2\n");
        assert_eq!(Settings::parse(&written).unwrap().tab_size, 2);
    }

    #[test]
    fn set_key_should_not_take_a_bracket_inside_a_string_for_a_table() {
        let text = "font_family = \"\"\"\n[Mono]\n\"\"\"\nfont_size = 13.0\n";
        assert_eq!(
            set_key(text, "font_size", &toml::Value::Float(15.)),
            "font_family = \"\"\"\n[Mono]\n\"\"\"\nfont_size = 15.0\n"
        );
    }

    #[test]
    fn set_key_should_leave_invalid_toml_alone() {
        assert_eq!(
            set_key("font_size = = 1\n", "font_size", &toml::Value::Float(15.)),
            "font_size = = 1\n"
        );
    }

    #[test]
    fn unset_key_should_keep_the_comment_above_the_assignment() {
        assert_eq!(
            unset_key("# mine\nsidebar_opacity = 0.5\n", "sidebar_opacity"),
            "# mine\n"
        );
        assert_eq!(
            unset_key(
                "# mine\nsidebar_opacity = 0.5\n\n# servers\n[servers]\n",
                "sidebar_opacity"
            ),
            "# mine\n\n# servers\n[servers]\n"
        );
        // `[a.b]` alone: `a` is implicit, so the comment goes above `[a.b]`'s header.
        assert_eq!(
            unset_key("# mine\nx = 1\n\n# b\n[a.b]\nc = 1\n", "x"),
            "# mine\n\n# b\n[a.b]\nc = 1\n"
        );
    }

    #[test]
    fn unset_key_should_keep_crlf_and_leave_tables_alone() {
        assert_eq!(
            unset_key(
                "theme = \"dusk\"\r\ntab_size = 2\r\n[servers]\r\ntab_size = []\r\n",
                "tab_size"
            ),
            "theme = \"dusk\"\r\n[servers]\r\ntab_size = []\r\n"
        );
    }

    #[test]
    fn unset_key_should_not_take_a_bracket_inside_a_string_for_a_table() {
        assert_eq!(
            unset_key(
                "font_family = \"\"\"\n[Mono]\n\"\"\"\ntab_size = 2\n",
                "tab_size"
            ),
            "font_family = \"\"\"\n[Mono]\n\"\"\"\n"
        );
    }

    #[test]
    fn set_key_should_add_the_first_key_below_the_comments_heading_the_file() {
        let theme = toml::Value::from("paper");
        assert_eq!(
            set_key("# mine\n", "theme", &theme),
            "# mine\ntheme = \"paper\"\n"
        );
        assert_eq!(
            set_key("# head\n\n[servers]\n", "theme", &theme),
            "# head\n\ntheme = \"paper\"\n[servers]\n"
        );
        // A comment right above a header is the table's, and stays with it.
        assert_eq!(
            set_key("# head\n\n# servers\n[servers]\n", "theme", &theme),
            "# head\n\ntheme = \"paper\"\n# servers\n[servers]\n"
        );
        assert_eq!(
            set_key("# servers\n[servers]\n", "theme", &theme),
            "theme = \"paper\"\n# servers\n[servers]\n"
        );
    }

    #[test]
    fn mixed_line_endings_should_come_out_as_the_majority() {
        assert_eq!(
            set_key("a = 1\r\nb = 2\r\nc = 3\n", "a", &2.into()),
            "a = 2\r\nb = 2\r\nc = 3\r\n"
        );
        assert_eq!(
            set_key("a = 1\r\n# c\nb = 2\n", "a", &2.into()),
            "a = 2\n# c\nb = 2\n"
        );
    }

    #[test]
    fn unset_key_should_keep_the_comment_above_a_dotted_key_that_follows() {
        assert_eq!(
            unset_key(
                "# mine\ntheme = \"dusk\"\nservers.rust = []\nservers.go = []\n",
                "theme"
            ),
            "# mine\nservers.rust = []\nservers.go = []\n"
        );
        assert_eq!(
            unset_key("# mine\nx = 1\n# c\na.b.c = 1\n[t]\n", "x"),
            "# mine\n# c\na.b.c = 1\n[t]\n"
        );
    }
}
