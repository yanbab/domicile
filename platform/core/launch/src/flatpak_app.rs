//! Finds an installed Flatpak app's files for `domicile open --electron`, and
//! the environment its sandbox would give it. See "Flatpak apps" in
//! `docs/architecture/ELECTRON-APPS.md`.
//!
//! A Flatpak entry's `Exec` is `flatpak run … <id> @@u %U @@`, which leads to
//! no `app.asar`. The deployment under `<installation>/app/<id>/current/active/files`
//! holds what `/app` is inside the sandbox, so the app's resources are there,
//! and its data belongs in `~/.var/app/<id>`. The app's main process runs
//! outside the sandbox: it gets the user's rights, not the app's
//! `finish-args`.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};

/// How deep under `files/` an app's `resources/` is looked for: `discord/resources`
/// is one, `extra/slack/resources` two.
const DEPTH: usize = 4;

/// A Flatpak app's command, read from an `Exec`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// The application id.
    pub id: String,
    /// The arguments for the app, less Flatpak's `@@` markers.
    pub args: Vec<String>,
}

/// Where Flatpak installs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installations(pub Vec<PathBuf>);

impl Installations {
    /// The user's, then the system's, as Flatpak orders them.
    pub fn of(home: &Path, var: impl Fn(&str) -> Option<PathBuf>) -> Self {
        let user = var("FLATPAK_USER_DIR").unwrap_or_else(|| {
            var("XDG_DATA_HOME")
                .unwrap_or_else(|| home.join(".local/share"))
                .join("flatpak")
        });
        let system = var("FLATPAK_SYSTEM_DIR").unwrap_or_else(|| PathBuf::from("/var/lib/flatpak"));
        Self(vec![user, system])
    }
}

/// The app `argv` runs, when it is `flatpak run … <id>`.
pub fn run_of(argv: &[String]) -> Option<Run> {
    let program = Path::new(argv.first()?).file_name()?;
    if program != "flatpak" {
        return None;
    }
    let mut words = argv[1..].iter().skip_while(|word| word.starts_with("--"));
    if words.next()? != "run" {
        return None;
    }
    let mut rest = words.peekable();
    // Options come first; the first word that isn't one is the id.
    while rest
        .peek()
        .is_some_and(|word| word.starts_with('-') && *word != "--")
    {
        rest.next();
    }
    let id = rest.next()?.clone();
    if !id.contains('.') {
        return None;
    }
    let args = rest.filter(|word| !word.starts_with("@@")).cloned().collect();
    Some(Run { id, args })
}

/// The script an app's own executable is: Electron gives it as `exe`, and
/// apps write it where they start themselves (an autostart entry), so it runs
/// the app on the engine again, with the arguments it was given.
pub fn launcher(domicile: &Path, target: &str, id: &str) -> String {
    let quoted = |text: &str| format!("'{}'", text.replace('\'', "'\\''"));
    format!(
        "#!/bin/sh\nexec {} open --electron {} -- flatpak run {} \"$@\"\n",
        quoted(&domicile.display().to_string()),
        quoted(target),
        quoted(id),
    )
}

/// The directory `/app` is for `id`: `…/app/<id>/current/active/files` of the
/// first installation that has it.
pub fn files_of(id: &str, installations: &Installations) -> Option<PathBuf> {
    installations.0.iter().find_map(|root| {
        fs::canonicalize(root.join("app").join(id).join("current/active/files"))
            .ok()
            .filter(|files| files.is_dir())
    })
}

/// The `resources/` under `files` that holds an app, nearest first.
pub fn resources_in(files: &Path) -> Option<PathBuf> {
    let mut queue = VecDeque::from([(files.to_path_buf(), 0)]);
    while let Some((dir, depth)) = queue.pop_front() {
        if dir.file_name().is_some_and(|name| name == "resources")
            && (dir.join("app.asar").is_file() || dir.join("app/package.json").is_file())
        {
            return Some(dir);
        }
        if depth == DEPTH {
            continue;
        }
        let mut below: Vec<PathBuf> = fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.path())
            .collect();
        below.sort();
        queue.extend(below.into_iter().map(|dir| (dir, depth + 1)));
    }
    None
}

/// What the sandbox would set for `id`: its own `FLATPAK_ID` and XDG
/// directories under `~/.var/app/<id>`, then the `[Environment]` of the app's
/// metadata (`files/../metadata`), so `userData` is where the app keeps it.
/// `HOME` is that directory too, so what an app writes under `~` stays out of
/// the user's. `XDG_STATE_HOME` stays the desktop's, `state`: `electron-host`
/// keeps the schemes an app registers there, and the desktop reads them from
/// its own.
pub fn environment(id: &str, home: &Path, state: &Path, files: &Path) -> Vec<(String, String)> {
    let own = home.join(".var/app").join(id);
    let mut env = vec![
        ("FLATPAK_ID".to_string(), id.to_string()),
        ("HOME".into(), own.display().to_string()),
        ("XDG_STATE_HOME".into(), state.display().to_string()),
        ("XDG_CONFIG_HOME".into(), own.join("config").display().to_string()),
        ("XDG_DATA_HOME".into(), own.join("data").display().to_string()),
        ("XDG_CACHE_HOME".into(), own.join("cache").display().to_string()),
    ];
    let metadata = files
        .parent()
        .and_then(|deployment| fs::read_to_string(deployment.join("metadata")).ok());
    for (key, value) in metadata.iter().flat_map(|text| section(text, "Environment")) {
        env.retain(|(have, _)| *have != key);
        env.push((key, value));
    }
    env
}

/// The `key=value` lines of `[name]` in an ini file.
fn section(text: &str, name: &str) -> Vec<(String, String)> {
    let mut inside = false;
    let mut lines = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(header) = line.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
            inside = header == name;
        } else if inside {
            if let Some((key, value)) = line.split_once('=') {
                lines.push((key.trim().to_string(), value.trim().to_string()));
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn a_flatpak_exec_names_its_app() {
        let run = run_of(&words(
            "/usr/bin/flatpak run --branch=stable --arch=x86_64 --command=freetube --file-forwarding io.freetubeapp.FreeTube @@u https://x @@",
        ))
        .unwrap();
        assert_eq!(run.id, "io.freetubeapp.FreeTube");
        assert_eq!(run.args, ["https://x"]);
    }

    #[test]
    fn other_programs_are_not_flatpak() {
        assert_eq!(run_of(&words("/opt/Slack/slack -s")), None);
        assert_eq!(run_of(&words("flatpak info io.x.Y")), None);
        assert_eq!(run_of(&words("flatpak run")), None);
    }

    fn deployed(root: &Path, id: &str, resources: &str) -> Installations {
        let active = root.join("app").join(id).join("x86_64/stable/abc");
        fs::create_dir_all(active.join("files").join(resources)).unwrap();
        fs::write(active.join("files").join(resources).join("app.asar"), "asar").unwrap();
        fs::write(
            active.join("metadata"),
            "[Application]\nname=a\n\n[Environment]\nELECTRON_TRASH=gio\n",
        )
        .unwrap();
        let current = root.join("app").join(id).join("current");
        fs::create_dir_all(&current).unwrap();
        std::os::unix::fs::symlink(&active, current.join("active")).unwrap();
        Installations(vec![root.to_path_buf()])
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("flatpak-app-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_deployment_leads_to_resources_and_the_sandbox_environment() {
        let root = temp("a");
        let installs = deployed(&root, "io.x.Y", "freetube/resources");
        let files = files_of("io.x.Y", &installs).unwrap();
        let resources = resources_in(&files).unwrap();
        assert!(resources.ends_with("files/freetube/resources"));
        let env = environment("io.x.Y", Path::new("/home/u"), Path::new("/state"), &files);
        let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!(get("XDG_CONFIG_HOME"), Some("/home/u/.var/app/io.x.Y/config"));
        assert_eq!(get("FLATPAK_ID"), Some("io.x.Y"));
        assert_eq!(get("HOME"), Some("/home/u/.var/app/io.x.Y"));
        assert_eq!(get("XDG_STATE_HOME"), Some("/state"));
        assert_eq!(get("ELECTRON_TRASH"), Some("gio"));
        assert_eq!(files_of("io.z.Z", &installs), None);
    }

    #[test]
    fn the_launcher_runs_the_app_again_with_its_arguments() {
        let text = launcher(Path::new("/usr/bin/domicile"), "io.x.Y.desktop", "io.x.Y");
        assert_eq!(
            text,
            "#!/bin/sh\nexec '/usr/bin/domicile' open --electron 'io.x.Y.desktop' -- flatpak run 'io.x.Y' \"$@\"\n"
        );
        assert!(launcher(Path::new("/a'b/domicile"), "t", "i").contains("'/a'\\''b/domicile'"));
    }

    #[test]
    fn extra_data_is_found_too() {
        let root = temp("b");
        let installs = deployed(&root, "com.slack.Slack", "extra/slack/resources");
        let files = files_of("com.slack.Slack", &installs).unwrap();
        assert!(resources_in(&files).unwrap().ends_with("extra/slack/resources"));
    }
}
