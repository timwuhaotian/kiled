//! Finding a language server. An app opened from the Dock gets launchd's bare `PATH`, while
//! servers live where shell profiles look (Homebrew, npm, rustup, nvm), so the login
//! shell's `PATH` is asked for once.

use std::{
    ffi::{OsStr, OsString},
    io::{BufRead, BufReader},
    os::unix::{ffi::OsStringExt, fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use crate::{language::Server, sys};

/// A shell profile slower than this is given up on; the app's own `PATH` is used instead.
const SHELL_TIMEOUT: Duration = Duration::from_secs(5);
const MARK: &str = "__KILED_PATH__";

/// The `PATH` an interactive login shell sets, or `None` if it couldn't be read in time.
#[must_use]
pub fn login_path() -> Option<OsString> {
    let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/zsh".into());
    let mut child = Command::new(&shell)
        .args([
            "-l",
            "-i",
            "-c",
            &format!("printf '\\n{MARK}%s{MARK}\\n' \"$PATH\""),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let deadline = Instant::now() + SHELL_TIMEOUT;
    let (done, output) = mpsc::channel();
    let _ = thread::Builder::new()
        .name("login-path".into())
        .spawn(move || {
            let _ = done.send(marked(BufReader::new(stdout)));
        });
    let found = output.recv_timeout(SHELL_TIMEOUT).ok().flatten();
    // The shell itself exits right after printing; if it lingers past the deadline it (and
    // whatever its profile left running in its group) is killed. Not reaped yet, so the
    // group is still the shell's.
    while child.try_wait().ok().flatten().is_none() {
        if Instant::now() >= deadline {
            let _ = sys::kill_group(child.id(), libc::SIGKILL);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let _ = child.wait();
    found
}

/// What the shell printed between the two marks. Reading stops at the line holding the
/// second: a job the profile started in the background may keep the pipe open long after
/// the shell is done, and waiting for the end of it would stall until the timeout.
///
/// Read as bytes: a profile may print text that isn't UTF-8 (a motd, a fortune), and `PATH`
/// itself may hold such a folder name.
fn marked(mut reader: impl BufRead) -> Option<OsString> {
    let mark = MARK.as_bytes();
    let find = |line: &[u8]| line.windows(mark.len()).position(|window| window == mark);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).ok()? == 0 {
            return None;
        }
        if let Some(start) = find(&line).map(|at| at + mark.len())
            && let Some(len) = find(&line[start..])
        {
            return Some(OsString::from_vec(line[start..start + len].to_vec()));
        }
    }
}

/// The `PATH` servers are looked up on and started with: the login shell's, then the app's,
/// then where developer tools usually live.
#[must_use]
pub fn server_path(login: Option<&OsStr>) -> OsString {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let usual = [
        home.as_ref().map(|home| home.join(".cargo/bin")),
        Some(PathBuf::from("/opt/homebrew/bin")),
        Some(PathBuf::from("/usr/local/bin")),
        home.as_ref().map(|home| home.join(".local/bin")),
        home.as_ref().map(|home| home.join(".bun/bin")),
        home.as_ref().map(|home| home.join(".volta/bin")),
    ];
    let mut dirs: Vec<PathBuf> = Vec::new();
    let own = std::env::var_os("PATH");
    let sources = login
        .into_iter()
        .chain(own.as_deref())
        .flat_map(std::env::split_paths)
        .chain(usual.into_iter().flatten());
    for dir in sources {
        if !dir.as_os_str().is_empty() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    std::env::join_paths(dirs).unwrap_or_default()
}

/// Where a server serving `path` runs: the open `folder` holding it, else the nearest folder
/// above it with one of the server's root `markers`, else the file's own folder.
#[must_use]
pub fn root_for(path: &Path, folder: Option<&Path>, markers: &[&str]) -> PathBuf {
    if let Some(folder) = folder
        && path.starts_with(folder)
    {
        return folder.to_owned();
    }
    let dir = path.parent().unwrap_or_else(|| Path::new("/"));
    dir.ancestors()
        .find(|dir| markers.iter().any(|marker| dir.join(marker).exists()))
        .unwrap_or(dir)
        .to_owned()
}

/// What `program` runs: itself if it is a path (`~` allowed), else the first executable of
/// that name on `path`.
#[must_use]
pub fn find_program(program: &str, path: &OsStr) -> Option<PathBuf> {
    if program.contains('/') {
        let expanded = match program.strip_prefix("~/") {
            Some(rest) => PathBuf::from(std::env::var_os("HOME")?).join(rest),
            None => PathBuf::from(program),
        };
        return is_executable(&expanded).then_some(expanded);
    }
    std::env::split_paths(path)
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable(candidate))
}

/// The program that runs `server`: the first on `PATH`, then (an npm server only) the
/// install in `project`'s own `node_modules/.bin`, passing over an npm package older than the
/// server needs.
///
/// `project` is the open folder the file is in, and `None` otherwise: a program inside a
/// project is the project's code, so it is never run for a file opened on its own, and is
/// only a fallback for one inside the folder the user opened.
#[must_use]
pub fn find_server(server: &Server, project: Option<&Path>, path: &OsStr) -> Option<PathBuf> {
    let local = project
        .filter(|_| server.npm.is_some())
        .map(|root| root.join("node_modules/.bin").join(server.command));
    std::env::split_paths(path)
        .map(|dir| dir.join(server.command))
        .chain(local)
        .filter(|candidate| is_executable(candidate))
        .find(|candidate| match server.npm {
            Some((package, minimum)) if minimum > 0 => {
                npm_major(candidate, package).is_some_and(|major| major >= minimum)
            }
            _ => true,
        })
}

/// The major version of the npm `package` a program (or the link to it) belongs to.
fn npm_major(program: &Path, package: &str) -> Option<u32> {
    let real = std::fs::canonicalize(program).ok()?;
    let dir = real.ancestors().find(|dir| {
        dir.file_name().is_some_and(|name| name == package)
            && dir
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "node_modules")
    })?;
    let manifest = std::fs::read_to_string(dir.join("package.json")).ok()?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest).ok()?;
    manifest["version"]
        .as_str()?
        .split('.')
        .next()?
        .parse()
        .ok()
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_should_be_the_folder_else_the_nearest_marker() {
        let dir = std::env::temp_dir().join(format!("kiled-root-{}", std::process::id()));
        let crate_dir = dir.join("tools/crate");
        std::fs::create_dir_all(crate_dir.join("src")).unwrap();
        std::fs::write(crate_dir.join("Cargo.toml"), "").unwrap();
        let file = crate_dir.join("src/main.rs");
        assert_eq!(
            (
                root_for(&file, Some(&dir), &["Cargo.toml"]),
                root_for(&file, None, &["Cargo.toml"]),
                root_for(&file, None, &[]),
            ),
            (dir.clone(), crate_dir.clone(), crate_dir.join("src"))
        );
    }

    #[test]
    fn find_program_should_search_the_path_in_order() {
        assert_eq!(
            find_program("sh", OsStr::new("/nonexistent:/bin:/usr/bin")),
            Some(PathBuf::from("/bin/sh"))
        );
        assert_eq!(
            find_program("no-such-server-kiled", OsStr::new("/bin")),
            None
        );
    }

    /// An npm install of `typescript` at `version` under `root`, linked from
    /// `root/node_modules/.bin/tsc` as npm does.
    fn install_typescript(root: &Path, version: &str) {
        use std::os::unix::fs::symlink;
        let package = root.join("node_modules/typescript");
        std::fs::create_dir_all(package.join("bin")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/.bin")).unwrap();
        std::fs::write(
            package.join("package.json"),
            format!(r#"{{"version": "{version}"}}"#),
        )
        .unwrap();
        let tsc = package.join("bin/tsc");
        std::fs::write(&tsc, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&tsc, std::fs::Permissions::from_mode(0o755)).unwrap();
        symlink("../typescript/bin/tsc", root.join("node_modules/.bin/tsc")).unwrap();
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kiled-npm-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn typescript() -> &'static Server {
        crate::language::SERVERS
            .iter()
            .find(|server| server.name == "typescript")
            .unwrap()
    }

    #[test]
    fn find_server_should_pass_over_an_old_install() {
        let dir = scratch("old");
        let old = dir.join("old");
        let new = dir.join("new");
        install_typescript(&old, "5.9.3");
        install_typescript(&new, "7.0.2");
        let global = new.join("node_modules/.bin");
        assert_eq!(
            (
                find_server(typescript(), Some(&old), global.as_os_str()),
                find_server(typescript(), Some(&old), OsStr::new("/bin")),
            ),
            (Some(global.join("tsc")), None)
        );
    }

    #[test]
    fn find_server_should_prefer_path() {
        let dir = scratch("path");
        let project = dir.join("project");
        let global = dir.join("global");
        install_typescript(&project, "7.0.1");
        install_typescript(&global, "7.0.2");
        let bin = global.join("node_modules/.bin");
        assert_eq!(
            (
                find_server(typescript(), Some(&project), bin.as_os_str()),
                find_server(typescript(), Some(&project), OsStr::new("/bin")),
            ),
            (
                Some(bin.join("tsc")),
                Some(project.join("node_modules/.bin/tsc"))
            )
        );
    }

    #[test]
    fn find_server_should_ignore_local_without_folder() {
        let dir = scratch("nofolder");
        install_typescript(&dir, "7.0.2");
        assert_eq!(find_server(typescript(), None, OsStr::new("/bin")), None);
    }

    #[test]
    fn marked_should_stop_at_the_second_mark() {
        /// What a background job holding the pipe open looks like: a read that never ends.
        struct Endless;
        impl std::io::Read for Endless {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                panic!("read past the marked line");
            }
        }
        let printed = format!("motd\n\n{MARK}/a:/b{MARK}\n");
        let reader = BufReader::new(std::io::Read::chain(printed.as_bytes(), Endless));
        assert_eq!(marked(reader).as_deref(), Some(OsStr::new("/a:/b")));
    }

    #[test]
    fn marked_should_read_past_text_that_isnt_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let printed = [
            b"caf\xe9 motd\n\n".as_slice(),
            MARK.as_bytes(),
            b"/a:/caf\xe9",
            MARK.as_bytes(),
            b"\n",
        ]
        .concat();
        assert_eq!(
            marked(printed.as_slice()).as_deref(),
            Some(OsStr::from_bytes(b"/a:/caf\xe9"))
        );
    }

    #[test]
    fn server_path_should_put_the_login_path_first_without_repeats() {
        let path = server_path(Some(OsStr::new("/a:/b:/a")));
        let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
        assert_eq!(&dirs[..2], &[PathBuf::from("/a"), PathBuf::from("/b")]);
        assert_eq!(
            dirs.iter().filter(|dir| **dir == Path::new("/a")).count(),
            1
        );
    }
}
