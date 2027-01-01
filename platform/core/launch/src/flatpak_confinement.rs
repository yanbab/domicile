//! What a Flatpak app's main process may reach when `electron-host` runs it
//! outside the sandbox: the files its Flatpak would show it, under Landlock.
//!
//! The paths are worked out here from the app's `metadata`, as Flatpak reads
//! them (`[Context] filesystems`), and applied by [`ruleset`] in the child
//! before it starts. D-Bus is not covered; see `docs/architecture/ELECTRON-APPS.md`.

use std::path::{Path, PathBuf};

use landlock::{
    Access, AccessFs, PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreated,
    RulesetCreatedAttr, ABI,
};

/// Set to anything to run a Flatpak app's main process without this.
pub const OFF: &str = "DOMICILE_FLATPAK_UNCONFINED";

/// The paths a confined process may use, and how.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Paths {
    pub read_only: Vec<PathBuf>,
    pub read_write: Vec<PathBuf>,
    /// Made before confining, as Flatpak makes `~/.var/app/<id>` on first run.
    pub create: Vec<PathBuf>,
}

/// What every app needs of the host to run at all: its programs, libraries,
/// configuration and name resolution.
const SYSTEM: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib32",
    "/lib64",
    "/etc",
    "/opt",
    "/nix",
    "/proc",
    "/sys",
    "/run/systemd/resolve",
];

/// Where an app writes whatever it likes, as in Flatpak's own sandbox.
const SCRATCH: &[&str] = &["/tmp", "/var/tmp", "/dev"];

/// The user directories `xdg-…` names stand for, under the home.
const USER_DIRECTORIES: &[(&str, &str)] = &[
    ("xdg-desktop", "Desktop"),
    ("xdg-documents", "Documents"),
    ("xdg-download", "Downloads"),
    ("xdg-music", "Music"),
    ("xdg-pictures", "Pictures"),
    ("xdg-public-share", "Public"),
    ("xdg-templates", "Templates"),
    ("xdg-videos", "Videos"),
];

/// Where `xdg-download` and the like are under `home`, from the text of
/// `user-dirs.dirs`, whose names the user's language may change.
fn user_folder(user_dirs: &str, name: &str, home: &Path, default: &str) -> PathBuf {
    let key = format!("XDG_{}_DIR", name.trim_start_matches("xdg-").replace('-', "_").to_uppercase());
    user_dirs
        .lines()
        .find_map(|line| line.trim().strip_prefix(&format!("{key}=")))
        .map(|value| value.trim().trim_matches('"'))
        .map(|value| match value.strip_prefix("$HOME") {
            Some(rest) => PathBuf::from(format!("{}{rest}", home.display())),
            None => PathBuf::from(value),
        })
        .unwrap_or_else(|| home.join(default))
}

/// What one `filesystems=` entry of the app's metadata gives, as Flatpak reads
/// it: its path and whether it is read-only, or nothing for an entry that
/// takes access away or names a place that is not a path.
fn entry(text: &str, home: &Path, user_dirs: &str) -> Option<(PathBuf, bool)> {
    let (name, mode) = match text.rsplit_once(':') {
        Some((name, mode @ ("ro" | "rw" | "create"))) => (name, mode),
        _ => (text, "rw"),
    };
    let read_only = mode == "ro";
    let under = |base: &str, rest: &str| {
        let mut path = home.join(base);
        if !rest.is_empty() {
            path.push(rest);
        }
        path
    };
    let path = match name {
        "home" => home.to_path_buf(),
        "host" => PathBuf::from("/"),
        "host-os" => PathBuf::from("/usr"),
        "host-etc" => PathBuf::from("/etc"),
        _ if name.starts_with('!') => return None,
        _ => {
            if let Some(rest) = name.strip_prefix("~/") {
                home.join(rest)
            } else if name.starts_with('/') {
                PathBuf::from(name)
            } else if let Some((_, folder)) = USER_DIRECTORIES
                .iter()
                .find(|(prefix, _)| name == *prefix)
            {
                user_folder(user_dirs, name, home, folder)
            } else if let Some((prefix, rest)) = name.split_once('/') {
                match prefix {
                    "xdg-config" => under(".config", rest),
                    "xdg-data" => under(".local/share", rest),
                    "xdg-cache" => under(".cache", rest),
                    "xdg-state" => under(".local/state", rest),
                    _ => return None,
                }
            } else {
                match name {
                    "xdg-config" => home.join(".config"),
                    "xdg-data" => home.join(".local/share"),
                    "xdg-cache" => home.join(".cache"),
                    _ => return None,
                }
            }
        }
    };
    Some((path, read_only))
}

/// What the app `id` may reach: its own `~/.var/app/<id>`, its deployment
/// `files`, what its `metadata` lists under `filesystems`, the system, and the
/// desktop's `state` directory and `runtime_dir`, where the Electron socket,
/// Wayland and the audio server are.
pub fn paths(
    id: &str,
    home: &Path,
    files: &Path,
    metadata: &str,
    runtime_dir: Option<&Path>,
    state: &Path,
    user_dirs: &str,
) -> Paths {
    let mut read_only: Vec<PathBuf> = SYSTEM.iter().map(PathBuf::from).collect();
    read_only.push(files.to_path_buf());
    let mut read_write: Vec<PathBuf> = SCRATCH.iter().map(PathBuf::from).collect();
    read_write.push(home.join(".var/app").join(id));
    read_write.push(state.join("domicile"));
    read_write.extend(runtime_dir.map(Path::to_path_buf));
    let listed = metadata
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != "[Context]")
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .find_map(|line| line.strip_prefix("filesystems="));
    let mut taken: Vec<PathBuf> = Vec::new();
    for item in listed.into_iter().flat_map(|list| list.split(';')) {
        let item = item.trim();
        if let Some(name) = item.strip_prefix('!') {
            taken.extend(entry(name, home, user_dirs).map(|(path, _)| path));
        } else if let Some((path, only)) = entry(item, home, user_dirs) {
            if only {
                read_only.push(path);
            } else {
                read_write.push(path);
            }
        }
    }
    read_only.retain(|path| !taken.contains(path));
    read_write.retain(|path| !taken.contains(path));
    let create = vec![home.join(".var/app").join(id), state.join("domicile")];
    Paths { read_only, read_write, create }
}

/// The Landlock ruleset for `paths`, made but not yet applied: apply it in the
/// child with `restrict_self`. A path that doesn't exist is left out, as
/// Flatpak does not mount one either.
pub fn ruleset(paths: &Paths) -> Result<RulesetCreated, String> {
    for path in &paths.create {
        let _ = std::fs::create_dir_all(path);
    }
    let abi = ABI::V3;
    let mut created = Ruleset::default()
        .handle_access(AccessFs::from_all(abi))
        .and_then(Ruleset::create)
        .map_err(|why| why.to_string())?;
    for (list, access) in [
        (&paths.read_only, AccessFs::from_read(abi)),
        (&paths.read_write, AccessFs::from_all(abi)),
    ] {
        for path in list {
            let Ok(fd) = PathFd::new(path) else { continue };
            created = created
                .add_rule(PathBeneath::new(fd, access))
                .map_err(|why| format!("{}: {why}", path.display()))?;
        }
    }
    Ok(created)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(filesystems: &str) -> String {
        format!("[Application]\nname=x\n\n[Context]\nshared=network;\nfilesystems={filesystems}\n")
    }

    fn of(filesystems: &str) -> Paths {
        paths(
            "io.x.Y",
            Path::new("/home/u"),
            Path::new("/fl/files"),
            &meta(filesystems),
            Some(Path::new("/run/user/1000")),
            Path::new("/home/u/.local/state"),
            "XDG_DOWNLOAD_DIR=\"$HOME/Téléchargements\"\n",
        )
    }

    #[test]
    fn an_app_gets_its_own_directory_its_files_and_the_system() {
        let paths = of("");
        assert!(paths
            .read_write
            .contains(&PathBuf::from("/home/u/.var/app/io.x.Y")));
        assert!(paths.read_write.contains(&PathBuf::from("/run/user/1000")));
        assert!(paths.read_only.contains(&PathBuf::from("/fl/files")));
        assert!(paths.read_only.contains(&PathBuf::from("/usr")));
        assert!(!paths.read_write.contains(&PathBuf::from("/home/u")));
    }

    #[test]
    fn the_metadata_lists_what_else_it_may_reach() {
        let paths = of("xdg-download;~/.mozilla:ro;xdg-config/chromium/NativeMessagingHosts;/srv/data:create");
        assert!(paths.read_write.contains(&PathBuf::from("/home/u/Téléchargements")));
        assert!(paths.read_only.contains(&PathBuf::from("/home/u/.mozilla")));
        assert!(paths
            .read_write
            .contains(&PathBuf::from("/home/u/.config/chromium/NativeMessagingHosts")));
        assert!(paths.read_write.contains(&PathBuf::from("/srv/data")));
    }

    #[test]
    fn a_taken_away_entry_is_not_reachable() {
        let paths = of("xdg-download;!xdg-download");
        assert!(!paths.read_write.contains(&PathBuf::from("/home/u/Téléchargements")));
    }

    #[test]
    fn host_is_everything_and_says_so() {
        assert!(of("host").read_write.contains(&PathBuf::from("/")));
    }
}
