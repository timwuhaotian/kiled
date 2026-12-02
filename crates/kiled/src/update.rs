//! Kiled updates itself (DESIGN.md §13). It reads `releases/manifest.toml` on `main`, or
//! `releases/latest.toml` where that is missing; when it names a newer version, it downloads
//! the DMG, checks the checksum, the version, the Developer ID team and Apple's notarization,
//! and keeps the app from it until Kiled quits. Quitting then replaces the running bundle, so
//! the next launch is the new version.

use std::{
    ffi::OsStr,
    fs,
    io::Read,
    os::unix::fs::DirBuilderExt as _,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use gpui::{App, AppContext as _, Global, MenuItem, actions};
use serde::Deserialize;

use crate::{
    settings::Settings,
    update_window::{self, Shown},
    workspace,
};

actions!(update, [CheckForUpdates, RestartToUpdate]);

/// Raw from `main`, where the release commit puts the DMG and this file together. The raw
/// host serves them: `github.com/<repo>/raw/<branch>/<file>` answers 504 on GitHub's edge,
/// so that route is never used.
const LATEST_URL: &str =
    "https://raw.githubusercontent.com/timwuhaotian/kiled/main/releases/latest.toml";
/// Read first: it names the DMG, so a release can move it. Copies from before it read only
/// `latest.toml`, whose format must therefore never change (`deny_unknown_fields`).
const MANIFEST_URL: &str =
    "https://raw.githubusercontent.com/timwuhaotian/kiled/main/releases/manifest.toml";
const DMG_URL: &str =
    "https://raw.githubusercontent.com/timwuhaotian/kiled/main/releases/Kiled-arm64.dmg";
/// Where a DMG named by `manifest.toml` must be: this repository on the raw host. Anyone who
/// could change the manifest could change the DMG beside it anyway, but a URL elsewhere (or one
/// curl would read as an option) is refused rather than trusted.
const DMG_URL_PREFIX: &str = "https://raw.githubusercontent.com/timwuhaotian/kiled/";
/// What every fetch may speak, redirects included: a redirect to `http:` or `file:` is refused.
const HTTPS: &str = "=https";
/// A manifest is two short lines; anything near this size isn't one.
const MANIFEST_MAX: &str = "65536";
/// The DMG is about 5 MB; the cap only stops a runaway or hostile download filling the disk.
const DMG_MAX: &str = "268435456";
/// The longest any helper (codesign, ditto, hdiutil…) may take before it is killed, so a hung
/// one can't stall a check, or Kiled's quit, for ever.
const DEADLINE: Duration = Duration::from_secs(120);
/// `hdiutil attach` has no timeout of its own, and is the helper most likely to hang.
const ATTACH_DEADLINE: Duration = Duration::from_secs(60);
/// Each helper's limit while Kiled quits, where someone is waiting for it to go: copying and
/// checking a ~15 MB app takes a second or two, so this only stops a hung one.
const QUIT_DEADLINE: Duration = Duration::from_secs(15);
/// After launch, so the check never competes with reopening the session.
const FIRST_CHECK: Duration = Duration::from_secs(5);
/// An editor stays open for days; one wakeup in hours keeps idle CPU at zero (A13).
const CHECK_EVERY: Duration = Duration::from_hours(6);
/// How often a download's size is read, and the update window redraws its bar.
pub const POLL: Duration = Duration::from_millis(100);

/// What a check is doing, for the update window to show.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Step {
    #[default]
    Checking,
    /// The DMG's bytes so far, and its size once the server has said it.
    Downloading {
        version: String,
        got: u64,
        total: Option<u64>,
    },
    Verifying {
        version: String,
    },
}

/// A check's current step: written by its thread, read by the update window.
#[derive(Debug, Default)]
pub struct Progress(Mutex<Step>);

impl Progress {
    pub fn step(&self) -> Step {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set(&self, step: Step) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = step;
    }
}

/// `releases/latest.toml`: the release's version and its DMG's SHA-256.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub version: String,
    pub sha256: String,
}

impl Manifest {
    /// # Errors
    /// If `text` isn't a manifest.
    pub fn parse(text: &str) -> Result<Self, String> {
        toml::from_str(text).map_err(|err| format!("latest.toml: {err}"))
    }
}

/// `releases/manifest.toml`: `latest.toml`'s fields and, optionally, the DMG's `url`. Unknown
/// keys are ignored, so later releases can add fields without breaking this copy.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub sha256: String,
    #[serde(default)]
    pub url: Option<String>,
}

impl Release {
    /// # Errors
    /// If `text` isn't a release manifest.
    pub fn parse(text: &str) -> Result<Self, String> {
        toml::from_str(text).map_err(|err| format!("manifest.toml: {err}"))
    }

    /// The manifest to check against, and the DMG's URL: [`DMG_URL`] when it names none, or
    /// one outside [`DMG_URL_PREFIX`].
    fn split(self) -> (Manifest, String) {
        let url = self
            .url
            .map(|url| url.trim().to_owned())
            .filter(|url| url.starts_with(DMG_URL_PREFIX))
            .unwrap_or_else(|| DMG_URL.to_owned());
        (
            Manifest {
                version: self.version,
                sha256: self.sha256,
            },
            url,
        )
    }
}

/// `major.minor.patch`, compared as numbers.
fn parse_version(text: &str) -> Option<[u64; 3]> {
    let mut parts = text.trim().split('.').map(|part| part.parse().ok());
    let version = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(version)
}

/// Whether `candidate` is a later version than `current`; anything unreadable is not.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    matches!(
        (parse_version(candidate), parse_version(current)),
        (Some(candidate), Some(current)) if candidate > current
    )
}

/// Failures a check can't get past by trying again: this copy of Kiled must be installed
/// differently first.
const NOT_INSTALLED: &str = "Kiled can only update an installed Kiled.app. Install a signed release, then open it to check for updates.";
const IN_DISK_IMAGE: &str = "Kiled is running from the disk image: drag it to Applications first";
const NOT_SIGNED: &str = "This copy of Kiled isn't signed with a Developer ID and can't update itself. Install a signed release to enable updates.";

/// Whether a check that failed with `err` could succeed if tried again: not for a copy of
/// Kiled that can't update itself at all.
pub fn can_retry(err: &str) -> bool {
    ![NOT_INSTALLED, IN_DISK_IMAGE, NOT_SIGNED].contains(&err)
}

/// The `.app` that `exe` runs in, if Kiled may replace it: not a bare binary (`cargo run`),
/// not the copy inside the DMG, and not one Gatekeeper translocated to a read-only place.
fn replaceable_bundle(exe: &Path) -> Result<PathBuf, &'static str> {
    let bundle = exe
        .parent()
        .filter(|dir| dir.ends_with("Contents/MacOS"))
        .and_then(|dir| dir.parent()?.parent())
        .filter(|bundle| bundle.extension().is_some_and(|ext| ext == "app"))
        .ok_or(NOT_INSTALLED)?;
    let path = bundle.to_string_lossy();
    if path.starts_with("/Volumes/") || path.contains("/AppTranslocation/") {
        return Err(IN_DISK_IMAGE);
    }
    Ok(bundle.to_owned())
}

/// Runs `program`; a failure is its stderr, else how it ended.
fn run(program: &str, args: &[&OsStr]) -> Result<String, String> {
    run_for(program, args, DEADLINE)
}

/// [`run`], killing `program` if it hasn't finished within `deadline`.
fn run_for(program: &str, args: &[&OsStr], deadline: Duration) -> Result<String, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("{program}: {err}"))?;
    // Drained on their own threads: a child that fills a pipe would otherwise block, and
    // never exit, while this thread waits for it.
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = drain(child.stdout.take().map(|pipe| Box::new(pipe) as _));
    let stderr = drain(child.stderr.take().map(|pipe| Box::new(pipe) as _));
    let status = wait_until(&mut child, Instant::now() + deadline).map_err(|err| {
        let name = Path::new(program).file_name().unwrap_or_default().display();
        format!("{name}: {err}")
    })?;
    // Both pipes are closed once it has exited (a helper of its own could keep one open, but
    // none of these programs leave one behind).
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    if status.success() {
        return Ok(String::from_utf8_lossy(&stdout).trim().to_owned());
    }
    Err(failure(program, status, &stderr))
}

/// Waits for `child` until `deadline`, then kills it.
fn wait_until(child: &mut Child, deadline: Instant) -> Result<ExitStatus, String> {
    let mut nap = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait().map_err(|err| err.to_string())? {
            return Ok(status);
        }
        let now = Instant::now();
        if now >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("didn't finish in time, so it was stopped".to_owned());
        }
        // Most helpers end within milliseconds; a slow one is polled less often.
        std::thread::sleep(nap.min(deadline - now));
        nap = (nap * 2).min(POLL);
    }
}

fn failure(program: &str, status: ExitStatus, stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    let name = Path::new(program).file_name().unwrap_or_default().display();
    let why = stderr.trim();
    match why.strip_prefix(&format!("{name}: ")) {
        // curl writes its own "curl: (56) …"; saying it twice helps nobody.
        Some(_) => why.to_owned(),
        None if why.is_empty() => format!("{name}: {status}"),
        None => format!("{name}: {why}"),
    }
}

/// The body size the last response in a `curl -D` dump gives; redirects come before it.
fn content_length(headers: &str) -> Option<u64> {
    let last = headers
        .rsplit_once("\nHTTP/")
        .map_or(headers, |(_, last)| last);
    last.lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())?
        })
        .filter(|&size| size > 0)
}

/// Downloads `url` to `to`, telling `progress` how much has arrived, by the file's size and
/// the headers curl writes before the body.
/// `protocols` is curl's `--proto` list: [`HTTPS`] but in tests.
fn download(
    url: &str,
    to: &Path,
    version: &str,
    progress: &Progress,
    protocols: &str,
) -> Result<(), String> {
    const CURL: &str = "/usr/bin/curl";
    let headers = to.with_extension("headers");
    let mut curl = Command::new(CURL)
        .args(["-fsSL", "--max-time", "900", "--max-filesize", DMG_MAX])
        .args(["--proto", protocols, "--proto-redir", protocols, "-D"])
        .arg(&headers)
        .arg("-o")
        .arg(to)
        // `--url`, so a URL starting with `-` can't be read as an option.
        .arg("--url")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("{CURL}: {err}"))?;
    let report = || {
        progress.set(Step::Downloading {
            version: version.to_owned(),
            got: fs::metadata(to).map_or(0, |file| file.len()),
            total: fs::read_to_string(&headers)
                .ok()
                .and_then(|headers| content_length(&headers)),
        });
    };
    let status = loop {
        report();
        match curl.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(POLL),
            Err(err) => return Err(format!("{CURL}: {err}")),
        }
    };
    report();
    let _ = fs::remove_file(&headers);
    if status.success() {
        return Ok(());
    }
    let mut stderr = Vec::new();
    if let Some(mut pipe) = curl.stderr.take() {
        let _ = pipe.read_to_end(&mut stderr);
    }
    Err(failure(CURL, status, &stderr))
}

/// The Developer ID team that signed `app`; `None` for an ad-hoc signature (a local build).
fn team_of(app: &Path) -> Option<String> {
    let output = Command::new("/usr/bin/codesign")
        .args(["-dv", "--verbose=2"])
        .arg(app)
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .find_map(|line| line.strip_prefix("TeamIdentifier="))
        .filter(|team| *team != "not set")
        .map(str::to_owned)
}

/// The version `app`'s Info.plist shows.
fn bundle_version(app: &Path, deadline: Duration) -> Result<String, String> {
    let plist = app.join("Contents/Info.plist");
    run_for(
        "/usr/libexec/PlistBuddy",
        &[
            "-c".as_ref(),
            "Print :CFBundleShortVersionString".as_ref(),
            plist.as_os_str(),
        ],
        deadline,
    )
}

/// How [`verify`] checks an app, and how long each helper it runs may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Checks {
    deadline: Duration,
    /// Ask `spctl` whether Apple notarized it: a network round trip at worst.
    notarization: bool,
}

/// Staging an update, in the background: every check.
const STAGING: Checks = Checks {
    deadline: DEADLINE,
    notarization: true,
};

/// Installing it as Kiled quits. `spctl` isn't asked again: the copy's version and its sealed
/// signature (`codesign --strict` against [`requirement`]) prove it is the code that passed
/// `spctl` when it was staged, and a quit must not wait on the network.
const AT_QUIT: Checks = Checks {
    deadline: QUIT_DEADLINE,
    notarization: false,
};

/// The designated requirement an update must meet: Kiled's identifier, signed with a
/// Developer ID Application certificate (the intermediate and leaf OIDs Apple gives those)
/// of `team`. The team alone would admit any other app or certificate type of that team.
fn requirement(team: &str) -> String {
    format!(
        "=anchor apple generic and identifier \"dev.kil.editor\" \
         and certificate 1[field.1.2.840.113635.100.6.2.6] exists \
         and certificate leaf[field.1.2.840.113635.100.6.1.13] exists \
         and certificate leaf[subject.OU] = \"{team}\""
    )
}

/// Checks that `app` is Kiled `version`, signed by `team`, and (as `checks` says) notarized by
/// Apple.
fn verify(app: &Path, version: &str, team: &str, checks: Checks) -> Result<(), String> {
    let shown = bundle_version(app, checks.deadline).map_err(|err| {
        format!("Kiled couldn't read the downloaded app's version, so the update wasn't installed. Try again later. ({err})")
    })?;
    if shown != version {
        return Err(format!(
            "The downloaded app is Kiled {shown}, not Kiled {version}. It wasn't installed; try again later."
        ));
    }
    let requirement = requirement(team);
    run_for(
        "/usr/bin/codesign",
        &[
            "--verify".as_ref(),
            "--deep".as_ref(),
            "--strict".as_ref(),
            "-R".as_ref(),
            requirement.as_ref(),
            app.as_os_str(),
        ],
        checks.deadline,
    )
    .map_err(|err| format!("The update's signature doesn't match this copy of Kiled, so it wasn't installed. Try again later. ({err})"))?;
    if !checks.notarization {
        return Ok(());
    }
    run_for(
        "/usr/sbin/spctl",
        &[
            "--assess".as_ref(),
            "--type".as_ref(),
            "execute".as_ref(),
            app.as_os_str(),
        ],
        checks.deadline,
    )
    .map_err(|err| {
        format!(
            "Apple hasn't notarized this update, so it wasn't installed. Try again later. ({err})"
        )
    })?;
    Ok(())
}

/// The text at `url`, over HTTPS only and at most [`MANIFEST_MAX`] bytes.
fn fetch_text(url: &str) -> Result<String, String> {
    run(
        "/usr/bin/curl",
        &[
            "-fsSL".as_ref(),
            "--max-time".as_ref(),
            "30".as_ref(),
            "--max-filesize".as_ref(),
            MANIFEST_MAX.as_ref(),
            "--proto".as_ref(),
            HTTPS.as_ref(),
            "--proto-redir".as_ref(),
            HTTPS.as_ref(),
            "--url".as_ref(),
            url.as_ref(),
        ],
    )
}

/// Reads the manifest at `url`.
///
/// # Errors
/// If it can't be fetched or parsed.
pub fn fetch_manifest(url: &str) -> Result<Manifest, String> {
    let text = fetch_text(url).map_err(|err| {
        format!("Kiled couldn't check for updates. Check your internet connection, or try again later. ({err})")
    })?;
    Manifest::parse(&text).map_err(|err| {
        format!("The update server returned invalid release information. Try again later. ({err})")
    })
}

/// The release to check against, and where its DMG is: from `manifest.toml` when it can be
/// read, else from `latest.toml` and [`DMG_URL`], as every Kiled before it did.
fn fetch_release() -> Result<(Manifest, String), String> {
    match fetch_text(MANIFEST_URL).and_then(|text| Release::parse(&text)) {
        Ok(release) => Ok(release.split()),
        Err(err) => {
            log::info!("update check: {err}; reading latest.toml");
            Ok((fetch_manifest(LATEST_URL)?, DMG_URL.to_owned()))
        }
    }
}

/// Creates `dir` and its parents, readable only by this user: another account on the Mac
/// must not swap the app staged there.
fn create_private(dir: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// Sets `dir`'s mode to `0700`, as [`create_private`] makes it.
fn make_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Whether something is mounted at `path`, a folder in `parent`: it is on another device.
fn is_mount_point(path: &Path, parent: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    match (fs::symlink_metadata(path), fs::metadata(parent)) {
        (Ok(path), Ok(parent)) => path.is_dir() && path.dev() != parent.dev(),
        _ => false,
    }
}

/// Downloads the DMG at `dmg_url` into `dir`, checks it against `manifest` and `team`, and
/// returns the app copied out of it. An app staged earlier for the same version is reused.
/// `protocols` is curl's `--proto` list for the download: [`HTTPS`] but in tests.
///
/// # Errors
/// If the download fails or any check does.
pub fn stage(
    manifest: &Manifest,
    dmg_url: &str,
    dir: &Path,
    team: &str,
    progress: &Progress,
    protocols: &str,
) -> Result<PathBuf, String> {
    let version = &manifest.version;
    let verifying = || {
        progress.set(Step::Verifying {
            version: version.clone(),
        });
    };
    let app = dir.join("Kiled.app");
    let mount = dir.join("mnt");
    // An attach stopped at its deadline by an earlier check may have mounted the image after
    // all: emptying `dir` would then reach into it, and the next attach fail.
    if is_mount_point(&mount, dir) {
        let _ = run(
            "/usr/bin/hdiutil",
            &[
                "detach".as_ref(),
                "-quiet".as_ref(),
                "-force".as_ref(),
                mount.as_os_str(),
            ],
        );
    }
    // Made private again before it's trusted: a cache from before `create_private` (or one
    // whose mode changed since) could have let another account swap the app in it.
    if app.exists() && make_private(dir).is_ok() {
        verifying();
        if verify(&app, version, team, STAGING).is_ok() {
            return Ok(app);
        }
    }
    let _ = fs::remove_dir_all(dir);
    create_private(dir).map_err(|err| {
        format!("Kiled couldn't create its update cache at {}. Check free disk space and folder permissions, then try again. ({err})", dir.display())
    })?;
    let dmg = dir.join("Kiled.dmg");
    download(dmg_url, &dmg, version, progress, protocols).map_err(|err| {
        format!("Kiled couldn't download the update. Check your internet connection, or try again later. ({err})")
    })?;
    verifying();
    let sum = run(
        "/usr/bin/shasum",
        &["-a".as_ref(), "256".as_ref(), dmg.as_os_str()],
    )
    .map_err(|err| {
        format!("Kiled couldn't verify the update's checksum, so it wasn't installed. Check for updates again to retry. ({err})")
    })?;
    if !sum
        .split_whitespace()
        .next()
        .is_some_and(|sum| sum.eq_ignore_ascii_case(&manifest.sha256))
    {
        return Err("The update download didn't match its checksum, so it wasn't installed. Check for updates again to retry the download.".to_owned());
    }
    let attached = run_for(
        "/usr/bin/hdiutil",
        &[
            "attach".as_ref(),
            "-nobrowse".as_ref(),
            "-readonly".as_ref(),
            "-noautoopen".as_ref(),
            "-quiet".as_ref(),
            "-mountpoint".as_ref(),
            mount.as_os_str(),
            dmg.as_os_str(),
        ],
        ATTACH_DEADLINE,
    );
    let detach = |force: bool| {
        let mut args = vec!["detach".as_ref(), "-quiet".as_ref(), mount.as_os_str()];
        if force {
            args.push("-force".as_ref());
        }
        run("/usr/bin/hdiutil", &args)
    };
    if let Err(err) = attached {
        // Stopped at its deadline, it may still have mounted the image.
        if mount.exists() {
            let _ = detach(true);
        }
        return Err(format!(
            "Kiled couldn't open the update disk image, so it wasn't installed. Check for updates again to retry. ({err})"
        ));
    }
    let copied = run(
        "/usr/bin/ditto",
        &[mount.join("Kiled.app").as_os_str(), app.as_os_str()],
    );
    if detach(false).is_err() {
        let _ = detach(true);
    }
    copied.map_err(|err| {
        format!("Kiled couldn't copy the update into its cache. Check free disk space and folder permissions, then try again. ({err})")
    })?;
    let _ = fs::remove_file(&dmg);
    verify(&app, version, team, STAGING).inspect_err(|_| {
        let _ = fs::remove_dir_all(&app);
    })?;
    Ok(app)
}

/// Replaces `bundle` with `staged`: copied in beside it, then two renames, so `bundle` is never
/// missing or half-written, and a failure leaves the old app in place. The running app keeps
/// the code it loaded. `check` is run on the copy beside `bundle` before anything is renamed
/// ([`verify`] outside tests): the staged app sat in the cache from download until quit, and
/// only what is checked there is what gets installed.
///
/// # Errors
/// If the folder can't be written, the copy (limited to `deadline`) fails, the copy fails
/// `check`, or a rename fails.
pub fn install(
    staged: &Path,
    bundle: &Path,
    deadline: Duration,
    check: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    install_with(staged, bundle, deadline, check, |from, to| {
        fs::rename(from, to)
    })
}

/// [`install`], with the rename to use, so tests can make one fail.
fn install_with(
    staged: &Path,
    bundle: &Path,
    deadline: Duration,
    check: impl FnOnce(&Path) -> Result<(), String>,
    rename: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    let (Some(parent), Some(name)) = (bundle.parent(), bundle.file_name()) else {
        return Err(format!("{}: not an app", bundle.display()));
    };
    let name = name.to_string_lossy();
    let new = parent.join(format!(".{name}.new"));
    let old = parent.join(format!(".{name}.old"));
    for leftover in [&new, &old] {
        let _ = fs::remove_dir_all(leftover);
    }
    run_for(
        "/usr/bin/ditto",
        &[staged.as_os_str(), new.as_os_str()],
        deadline,
    )?;
    if let Err(err) = check(&new) {
        let _ = fs::remove_dir_all(&new);
        return Err(err);
    }
    if let Err(err) = rename(bundle, &old) {
        let _ = fs::remove_dir_all(&new);
        return Err(format!("{}: {err}", bundle.display()));
    }
    if let Err(err) = rename(&new, bundle) {
        let _ = fs::remove_dir_all(&new);
        if let Err(back) = rename(&old, bundle) {
            // Nothing is at `bundle` now: say where the app is, so it can be moved back.
            return Err(format!(
                "{}: {err}; putting the old app back failed too ({back}), so it is at {}",
                bundle.display(),
                old.display()
            ));
        }
        return Err(format!("{}: {err}", bundle.display()));
    }
    let _ = fs::remove_dir_all(&old);
    Ok(())
}

/// Whether Kiled can create files in `dir`, which replacing the bundle needs.
fn writable(dir: &Path) -> Result<(), String> {
    let probe = dir.join(format!(".kiled-update-{}", std::process::id()));
    fs::create_dir(&probe)
        .and_then(|()| fs::remove_dir(&probe))
        .map_err(|err| {
            format!("Kiled can't install updates in {}. Move Kiled to a folder you can write, then try again. ({err})", dir.display())
        })
}

/// `~/Library/Caches/dev.kil.editor/update`.
fn cache_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Library/Caches/dev.kil.editor/update"))
        .ok_or_else(|| {
            "Kiled can't store updates because it can't find your home directory. Check that HOME is set, then try again.".to_owned()
        })
}

/// A newer Kiled, checked and waiting for Kiled to quit.
#[derive(Clone)]
struct Ready {
    version: String,
    app: PathBuf,
    bundle: PathBuf,
    /// The running app's team, which the copy installed at quit is checked against again.
    team: String,
}

enum Found {
    UpToDate,
    Ready(Ready),
}

/// One check, start to end; blocks, so it runs on a background thread.
fn find(current: &str, progress: &Progress) -> Result<Found, String> {
    let exe = std::env::current_exe().map_err(|err| {
        format!("Kiled can't locate the running app ({err}). Reopen Kiled and try again.")
    })?;
    let bundle = replaceable_bundle(&exe)?;
    let team = team_of(&bundle).ok_or(NOT_SIGNED)?;
    let (manifest, dmg_url) = fetch_release()?;
    if !is_newer(&manifest.version, current) {
        return Ok(Found::UpToDate);
    }
    writable(bundle.parent().unwrap_or(&bundle))?;
    let app = stage(&manifest, &dmg_url, &cache_dir()?, &team, progress, HTTPS)?;
    Ok(Found::Ready(Ready {
        version: manifest.version,
        app,
        bundle,
        team,
    }))
}

#[derive(Default)]
struct Updater {
    /// The check under way.
    checking: Option<Arc<Progress>>,
    /// Someone chose Check for Updates, and is told the outcome.
    asked: bool,
    ready: Option<Ready>,
    /// Restart to Update: open the new app once this one has quit.
    reopen: bool,
}

impl Global for Updater {}

/// Starts the checks and installs a staged update whenever Kiled quits.
pub fn init(cx: &mut App) {
    cx.set_global(Updater::default());
    cx.on_action(|_: &CheckForUpdates, cx| check_now(cx));
    cx.on_action(|_: &RestartToUpdate, cx| restart(cx));
    cx.on_app_quit(|cx| {
        install_on_quit(cx);
        async {}
    })
    .detach();
    cx.spawn(async move |cx| {
        let mut wait = FIRST_CHECK;
        loop {
            cx.background_executor().timer(wait).await;
            wait = CHECK_EVERY;
            let checked = cx.update(|cx| {
                if cx.global::<Settings>().auto_update {
                    check(false, cx);
                }
            });
            if checked.is_err() {
                return;
            }
        }
    })
    .detach();
}

/// The Kiled menu's update item: Check for Updates…, or Restart to Update once one is ready.
pub fn menu_item(cx: &App) -> MenuItem {
    match cx
        .try_global::<Updater>()
        .and_then(|updater| updater.ready.as_ref())
    {
        Some(ready) => MenuItem::action(
            format!("Restart to Update to {}", ready.version),
            RestartToUpdate,
        ),
        None => MenuItem::action("Check for Updates…", CheckForUpdates),
    }
}

/// Check for Updates…: a check whose progress and outcome the update window shows.
pub fn check_now(cx: &mut App) {
    check(true, cx);
}

/// The updater's state without its timer or quit hook, for tests that run checks.
#[cfg(test)]
pub fn init_for_test(cx: &mut App) {
    cx.set_global(Updater::default());
}

/// Restart to Update: quits as ⌘Q does, asking about unsaved files, then installs and opens
/// the new Kiled.
pub fn restart(cx: &mut App) {
    if cx.global::<Updater>().ready.is_some() {
        workspace::quit_to_update(cx);
    }
}

/// A Restart to Update quit is going ahead: once this process is gone, the new Kiled opens.
pub fn reopen_on_quit(cx: &mut App) {
    cx.global_mut::<Updater>().reopen = true;
}

fn check(asked: bool, cx: &mut App) {
    let updater = cx.global_mut::<Updater>();
    if let Some(ready) = &updater.ready {
        if asked {
            let shown = Shown::Ready(ready.version.clone());
            update_window::show(shown, cx);
        }
        return;
    }
    updater.asked |= asked;
    let progress = match updater.checking.clone() {
        Some(progress) => progress,
        None => start(cx),
    };
    if asked {
        update_window::show(Shown::Working(progress), cx);
    }
}

/// Starts a check on a background thread; `checked` gets its outcome.
fn start(cx: &mut App) -> Arc<Progress> {
    let progress = Arc::new(Progress::default());
    cx.global_mut::<Updater>().checking = Some(progress.clone());
    let found = cx.background_spawn({
        let progress = progress.clone();
        async move { find(env!("CARGO_PKG_VERSION"), &progress) }
    });
    cx.spawn(async move |cx| {
        let found = found.await;
        let _ = cx.update(|cx| checked(found, cx));
    })
    .detach();
    progress
}

fn checked(found: Result<Found, String>, cx: &mut App) {
    let updater = cx.global_mut::<Updater>();
    updater.checking = None;
    let asked = std::mem::take(&mut updater.asked);
    let shown = match found {
        Ok(Found::Ready(ready)) => {
            log::info!("Kiled {} is ready to install", ready.version);
            let version = ready.version.clone();
            updater.ready = Some(ready);
            cx.set_menus(crate::menus(cx));
            Shown::Ready(version)
        }
        Ok(Found::UpToDate) => Shown::UpToDate,
        Err(err) => {
            log::warn!("update check: {err}");
            Shown::Failed(err)
        }
    };
    if asked {
        update_window::show(shown, cx);
    }
}

fn install_on_quit(cx: &mut App) {
    let Some(updater) = cx.try_global::<Updater>() else {
        return;
    };
    let Some(ready) = updater.ready.clone() else {
        return;
    };
    let reopen = updater.reopen;
    // The bundle may have been replaced by hand since the update was staged (a maintainer
    // installing a release); a newer app there stays, and the stale download goes.
    let on_disk = bundle_version(&ready.bundle, AT_QUIT.deadline).ok();
    let stale = on_disk
        .as_deref()
        .is_some_and(|on_disk| !is_newer(&ready.version, on_disk));
    if stale {
        log::info!(
            "Kiled {} is installed already; not replacing it with {}",
            on_disk.unwrap_or_default(),
            ready.version
        );
    } else if let Err(err) = install(&ready.app, &ready.bundle, AT_QUIT.deadline, |new| {
        verify(new, &ready.version, &ready.team, AT_QUIT)
    }) {
        log::error!("installing Kiled {}: {err}", ready.version);
        return;
    }
    if let Some(dir) = ready.app.parent() {
        let _ = fs::remove_dir_all(dir);
    }
    if reopen {
        // Once this process is gone, so macOS opens the new bundle and not this one again.
        let spawned = Command::new("/bin/sh")
            .args([
                "-c",
                r#"while kill -0 "$1" 2>/dev/null; do sleep 0.2; done; exec /usr/bin/open "$2""#,
                "sh",
            ])
            .arg(std::process::id().to_string())
            .arg(&ready.bundle)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Err(err) = spawned {
            log::error!("reopening Kiled: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_newer_should_compare_numbers_not_text() {
        assert_eq!(
            [
                is_newer("0.0.10", "0.0.9"),
                is_newer("0.1.0", "0.0.99"),
                is_newer("0.0.5", "0.0.5"),
                is_newer("0.0.4", "0.0.5"),
                is_newer("0.0.x", "0.0.5"),
                is_newer("0.0.6.1", "0.0.5"),
            ],
            [true, true, false, false, false, false]
        );
    }

    #[test]
    fn the_release_urls_should_come_from_the_raw_host() {
        // github.com/<repo>/raw/<branch>/<file> answers 504 on GitHub's edge, so every
        // file Kiled fetches comes from raw.githubusercontent.com instead.
        for url in [LATEST_URL, MANIFEST_URL, DMG_URL] {
            assert!(
                url.starts_with("https://raw.githubusercontent.com/"),
                "{url}"
            );
        }
    }

    #[test]
    fn a_failure_should_not_name_the_program_twice() {
        let status = Command::new("/usr/bin/false").status().unwrap();
        assert_eq!(
            failure(
                "/usr/bin/curl",
                status,
                b"curl: (56) The requested URL returned error: 504\n",
            ),
            "curl: (56) The requested URL returned error: 504"
        );
        assert_eq!(
            failure("/usr/bin/curl", status, b""),
            "curl: exit status: 1"
        );
        assert_eq!(
            failure("/usr/bin/codesign", status, b"bundle not signed\n"),
            "codesign: bundle not signed"
        );
    }

    #[test]
    fn manifest_should_parse_and_reject_unknown_keys() {
        assert_eq!(
            Manifest::parse("version = \"0.0.6\"\nsha256 = \"ab\"\n"),
            Ok(Manifest {
                version: "0.0.6".into(),
                sha256: "ab".into()
            })
        );
        assert!(Manifest::parse("version = \"0.0.6\"\nurl = \"x\"\n").is_err());
        // Installed copies parse latest.toml with exactly this type: a url there breaks them.
        assert!(
            Manifest::parse("version = \"0.0.6\"\nsha256 = \"ab\"\nurl = \"https://x\"\n").is_err()
        );
    }

    #[test]
    fn a_release_should_take_its_url_and_ignore_keys_it_does_not_know() {
        let plain = Release::parse("version = \"0.0.6\"\nsha256 = \"ab\"\n").unwrap();
        let moved = Release::parse(
            "version = \"0.0.6\"\nsha256 = \"ab\"\nurl = \" https://raw.githubusercontent.com/timwuhaotian/kiled/v2/K.dmg \"\nnotes = \"x\"\n\n[later]\nkey = 1\n",
        )
        .unwrap();
        let manifest = Manifest {
            version: "0.0.6".into(),
            sha256: "ab".into(),
        };
        assert_eq!(
            (plain.split(), moved.split()),
            (
                (manifest.clone(), DMG_URL.to_owned()),
                (
                    manifest,
                    "https://raw.githubusercontent.com/timwuhaotian/kiled/v2/K.dmg".to_owned()
                )
            )
        );
        assert!(Release::parse("version = \"0.0.6\"\n").is_err());
    }

    #[test]
    fn a_release_url_outside_this_repository_should_fall_back_to_the_dmg_beside_it() {
        let url_of = |url: &str| {
            Release::parse(&format!(
                "version = \"0.0.6\"\nsha256 = \"ab\"\nurl = \"{url}\"\n"
            ))
            .unwrap()
            .split()
            .1
        };
        for url in [
            "https://example.com/K.dmg",
            "-o/tmp/x",
            "http://raw.githubusercontent.com/timwuhaotian/kiled/main/K.dmg",
            "https://raw.githubusercontent.com/timwuhaotian/kiled-fork/main/K.dmg",
            "https://raw.githubusercontent.com.evil/timwuhaotian/kiled/K.dmg",
            "",
        ] {
            assert_eq!(url_of(url), DMG_URL, "{url}");
        }
    }

    #[test]
    fn a_url_starting_with_a_dash_should_not_be_read_as_a_curl_option() {
        // As an option, `--version` would print curl's version and succeed.
        assert!(fetch_text("--version").is_err());
        let to = scratch("dash").join("Kiled.dmg");
        assert!(download("--version", &to, "9.9.9", &Progress::default(), HTTPS).is_err());
    }

    #[test]
    fn a_failure_only_an_installed_signed_copy_gets_past_should_not_offer_a_retry() {
        let not_installed = replaceable_bundle(Path::new("/tmp/kiled")).unwrap_err();
        assert_eq!(
            [
                can_retry(not_installed),
                can_retry(NOT_SIGNED),
                can_retry(IN_DISK_IMAGE),
                can_retry("Kiled couldn't check for updates. (curl: (6))"),
            ],
            [false, false, false, true]
        );
    }

    #[test]
    fn installing_at_quit_should_skip_the_network_and_bound_each_helper() {
        // Copy, version, signature, plus the installed version read first: four helpers,
        // each of which may hang, and none of them asks Apple's servers.
        assert_eq!((AT_QUIT.notarization, STAGING.notarization), (false, true));
        assert!(AT_QUIT.deadline * 4 <= Duration::from_secs(60));
    }

    #[test]
    fn a_mount_point_should_be_told_from_a_plain_folder() {
        let dir = scratch("mount");
        fs::create_dir(dir.join("mnt")).unwrap();
        assert_eq!(
            [
                is_mount_point(Path::new("/dev"), Path::new("/")),
                is_mount_point(&dir.join("mnt"), &dir),
                is_mount_point(&dir.join("nothing"), &dir),
            ],
            [true, false, false]
        );
    }

    /// The release commit writes both manifests from one build: they must agree.
    #[test]
    fn the_committed_manifests_should_agree() {
        let releases = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../releases");
        let latest =
            Manifest::parse(&fs::read_to_string(releases.join("latest.toml")).unwrap()).unwrap();
        // Absent until the first release made by a release.sh that writes it.
        let Ok(text) = fs::read_to_string(releases.join("manifest.toml")) else {
            return;
        };
        let (manifest, url) = Release::parse(&text).unwrap().split();
        assert_eq!((manifest, url.as_str()), (latest, DMG_URL));
    }

    #[test]
    fn the_requirement_should_pin_kiled_and_a_developer_id_application_certificate() {
        assert_eq!(
            requirement("43VLF3KTFZ"),
            "=anchor apple generic and identifier \"dev.kil.editor\" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"43VLF3KTFZ\""
        );
    }

    #[test]
    fn a_helper_that_hangs_should_be_stopped_at_its_deadline() {
        let started = Instant::now();
        let hung = run_for("/bin/sleep", &["30".as_ref()], Duration::from_millis(200));
        assert_eq!(
            hung,
            Err("sleep: didn't finish in time, so it was stopped".to_owned())
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_helper_with_more_output_than_a_pipe_holds_should_still_finish() {
        let out = run_for(
            "/bin/sh",
            &["-c".as_ref(), "yes | head -c 300000".as_ref()],
            Duration::from_secs(20),
        )
        .unwrap();
        assert_eq!(out.len(), 299_999);
    }

    #[test]
    fn only_an_installed_bundle_should_be_replaceable() {
        let bundle = |exe: &str| replaceable_bundle(Path::new(exe)).ok();
        assert_eq!(
            [
                bundle("/Applications/Kiled.app/Contents/MacOS/kiled"),
                bundle("/Users/me/code/kiled/target/release/kiled"),
                bundle("/Volumes/Kiled/Kiled.app/Contents/MacOS/kiled"),
                bundle(
                    "/private/var/folders/x/AppTranslocation/1/d/Kiled.app/Contents/MacOS/kiled"
                ),
            ],
            [
                Some(PathBuf::from("/Applications/Kiled.app")),
                None,
                None,
                None
            ]
        );
    }

    #[test]
    fn content_length_should_be_the_last_responses() {
        let redirected = "HTTP/2 302 \r\ncontent-length: 0\r\n\r\nHTTP/2 200 \r\nContent-Length: 4570610\r\n\r\n";
        assert_eq!(
            [
                content_length(redirected),
                content_length("HTTP/2 302 \r\ncontent-length: 0\r\n\r\n"),
                content_length("HTTP/2 302 \r\ncontent-length: 9\r\n\r\nHTTP/2 200 \r\n"),
                content_length("Content-Length: 94\r\nAccept-ranges: bytes\r\n"),
            ],
            [Some(4_570_610), None, None, Some(94)]
        );
    }

    /// Tests download from the repository's own `releases/`.
    const TEST_PROTOCOLS: &str = "=https,file";

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kiled-update-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_app(at: &Path, version: &str) {
        fs::create_dir_all(at.join("Contents/MacOS")).unwrap();
        fs::write(at.join("Contents/MacOS/kiled"), version).unwrap();
    }

    #[test]
    fn install_should_swap_the_bundle_and_leave_nothing_beside_it() {
        let dir = scratch("install");
        let (bundle, staged) = (dir.join("Apps/Kiled.app"), dir.join("cache/Kiled.app"));
        fake_app(&bundle, "old");
        fake_app(&staged, "new");
        install(&staged, &bundle, DEADLINE, |_| Ok(())).unwrap();
        let mut left: Vec<_> = fs::read_dir(dir.join("Apps"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(
            (
                fs::read_to_string(bundle.join("Contents/MacOS/kiled")).unwrap(),
                left
            ),
            (
                "new".to_owned(),
                vec![std::ffi::OsString::from("Kiled.app")]
            )
        );
    }

    #[test]
    fn install_should_keep_the_old_app_when_the_new_one_is_missing() {
        let dir = scratch("missing");
        let bundle = dir.join("Kiled.app");
        fake_app(&bundle, "old");
        assert!(
            install(
                &dir.join("nowhere/Kiled.app"),
                &bundle,
                DEADLINE,
                |_| Ok(())
            )
            .is_err()
        );
        assert_eq!(
            fs::read_to_string(bundle.join("Contents/MacOS/kiled")).unwrap(),
            "old"
        );
    }

    #[test]
    fn install_should_refuse_a_copy_that_fails_its_check() {
        let dir = scratch("refused");
        let (bundle, staged) = (dir.join("Apps/Kiled.app"), dir.join("cache/Kiled.app"));
        fake_app(&bundle, "old");
        fake_app(&staged, "tampered");
        let checked = std::cell::RefCell::new(None);
        let refused = install(&staged, &bundle, DEADLINE, |new| {
            checked.replace(Some(
                fs::read_to_string(new.join("Contents/MacOS/kiled")).unwrap(),
            ));
            Err("bad signature".to_owned())
        });
        let left: Vec<_> = fs::read_dir(dir.join("Apps"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            (
                refused,
                checked.into_inner().as_deref(),
                fs::read_to_string(bundle.join("Contents/MacOS/kiled")).unwrap(),
                left
            ),
            (
                Err("bad signature".to_owned()),
                // The copy beside the bundle is what's checked, not the cache's.
                Some("tampered"),
                "old".to_owned(),
                vec![std::ffi::OsString::from("Kiled.app")]
            )
        );
    }

    #[test]
    fn a_failed_rollback_should_say_where_the_old_app_is() {
        let dir = scratch("rollback");
        let (bundle, staged) = (dir.join("Apps/Kiled.app"), dir.join("cache/Kiled.app"));
        fake_app(&bundle, "old");
        fake_app(&staged, "new");
        // Only the first rename, the old app aside, works.
        let renames = std::cell::Cell::new(0);
        let err = install_with(
            &staged,
            &bundle,
            DEADLINE,
            |_| Ok(()),
            |from, to| {
                renames.set(renames.get() + 1);
                if renames.get() == 1 {
                    fs::rename(from, to)
                } else {
                    Err(std::io::Error::other("disk gone"))
                }
            },
        )
        .unwrap_err();
        let old = dir.join("Apps/.Kiled.app.old");
        assert!(
            err.ends_with(&format!("so it is at {}", old.display())),
            "{err}"
        );
        assert_eq!(
            fs::read_to_string(old.join("Contents/MacOS/kiled")).unwrap(),
            "old"
        );
    }

    #[test]
    fn the_update_cache_should_be_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("private").join("Caches/dev.kil.editor/update");
        create_private(&dir).unwrap();
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn downloads_should_refuse_anything_but_https() {
        let dmg = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../releases/Kiled-arm64.dmg");
        let url = format!("file://{}", fs::canonicalize(&dmg).unwrap().display());
        let to = scratch("https-only").join("Kiled.dmg");
        let refused = download(&url, &to, "9.9.9", &Progress::default(), HTTPS);
        assert!(refused.is_err_and(|err| err.starts_with("curl: (1)")));
        assert!(!to.exists());
    }

    #[test]
    fn download_should_report_every_byte_of_a_known_size() {
        let dmg = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../releases/Kiled-arm64.dmg");
        let size = fs::metadata(&dmg).unwrap().len();
        let to = scratch("download").join("Kiled.dmg");
        let progress = Progress::default();
        let url = format!("file://{}", fs::canonicalize(&dmg).unwrap().display());
        download(&url, &to, "9.9.9", &progress, TEST_PROTOCOLS).unwrap();
        assert_eq!(
            (progress.step(), to.with_extension("headers").exists()),
            (
                Step::Downloading {
                    version: "9.9.9".into(),
                    got: size,
                    total: Some(size),
                },
                false
            )
        );
        let missing = download(
            "file:///nowhere/Kiled.dmg",
            &to,
            "9.9.9",
            &progress,
            TEST_PROTOCOLS,
        );
        assert!(missing.is_err_and(|err| err.starts_with("curl: ")));
    }

    /// The release on `main` end to end, from the repository instead of GitHub: the manifest
    /// matches the DMG, and the app in it passes every check an update makes.
    #[test]
    fn the_committed_release_should_pass_the_checks_an_update_makes() {
        let releases = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../releases");
        let manifest =
            Manifest::parse(&fs::read_to_string(releases.join("latest.toml")).unwrap()).unwrap();
        let dmg = fs::canonicalize(releases.join("Kiled-arm64.dmg")).unwrap();
        let dir = scratch("stage");
        let url = format!("file://{}", dmg.display());
        let progress = Progress::default();
        let staged = stage(
            &manifest,
            &url,
            &dir,
            "43VLF3KTFZ",
            &progress,
            TEST_PROTOCOLS,
        )
        .unwrap();
        assert!(staged.join("Contents/MacOS/kiled").is_file());
        assert_eq!(
            progress.step(),
            Step::Verifying {
                version: manifest.version.clone()
            }
        );
        assert!(verify(&staged, &manifest.version, "AAAAAAAAAA", STAGING).is_err());

        // Staged again: the app is reused, and its cache made private again.
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
            let reused = stage(
                &manifest,
                "file:///nowhere/Kiled.dmg",
                &dir,
                "43VLF3KTFZ",
                &progress,
                TEST_PROTOCOLS,
            );
            assert_eq!(
                (
                    reused,
                    fs::metadata(&dir).unwrap().permissions().mode() & 0o777
                ),
                (Ok(staged.clone()), 0o700)
            );
        }

        // Installing it checks the copy beside the bundle again, as quitting does: one changed
        // in the cache after it was verified there is refused, and the installed app stays.
        let bundle = dir.join("Apps/Kiled.app");
        fake_app(&bundle, "old");
        let check = |new: &Path| verify(new, &manifest.version, "43VLF3KTFZ", AT_QUIT);
        fs::write(staged.join("Contents/Resources/planted"), "x").unwrap();
        assert!(install(&staged, &bundle, AT_QUIT.deadline, check).is_err());
        assert_eq!(
            fs::read_to_string(bundle.join("Contents/MacOS/kiled")).unwrap(),
            "old"
        );
        fs::remove_file(staged.join("Contents/Resources/planted")).unwrap();
        install(&staged, &bundle, AT_QUIT.deadline, check).unwrap();
        assert_eq!(
            bundle_version(&bundle, DEADLINE),
            Ok(manifest.version.clone())
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
