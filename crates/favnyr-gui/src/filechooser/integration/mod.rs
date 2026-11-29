//! Lazy, off-thread portal configuration for native packaged installations.

mod preferences;

use crate::{MainWindow, PortalSetupStatus};
use preferences::{Error, Preferences, Result, State};
use slint::ComponentHandle;
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

struct Environment {
    preferences: Preferences,
    data_dirs: Vec<PathBuf>,
}

/// The XDG Desktop Portal release from which it no longer answers from the
/// first configuration file alone: for an interface that file does not name,
/// it carries on to the next one. A single preference of our own then leaves
/// everything the desktop declares in place.
///
/// This is the version of the portal installed on the machine, which has
/// nothing to do with Favnyr's own.
const SEARCH_CONTINUES_FROM: (u32, u32, u32) = (1, 21, 1);

/// The first file of that name under the data directories.
fn data_file(data_dirs: &[PathBuf], relative: &str) -> Result<Option<String>> {
    for dir in data_dirs {
        if let Some(text) = preferences::read(&dir.join(relative))? {
            return Ok(Some(text));
        }
    }
    Ok(None)
}

/// The version string a program answers with, kept to what `--version`
/// prints on its own line: a trailing `1.22.1` after the program's name.
fn parse_version(answer: &str) -> Option<(u32, u32, u32)> {
    let mut numbers = answer
        .lines()
        .next()?
        .split_whitespace()
        .next_back()?
        .split('.')
        // Leading digits only, so a build suffix such as `-rc2` is dropped
        // rather than taken for part of the number.
        .map(|part| {
            part.split(|c: char| !c.is_ascii_digit())
                .next()
                .filter(|digits| !digits.is_empty())
                .and_then(|digits| digits.parse().ok())
        });
    let major = numbers.next()??;
    let minor = numbers.next().flatten().unwrap_or(0);
    let patch = numbers.next().flatten().unwrap_or(0);
    Some((major, minor, patch))
}

/// Asks a program for its version, giving up rather than waiting on one that
/// never answers. Its output is a single short line, so reading it once the
/// program has finished cannot fill a pipe and block it.
fn ask_version(binary: &Path) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut answer = String::new();
    child.stdout.take()?.read_to_string(&mut answer).ok()?;
    Some(answer)
}

/// Whether the installed portal carries its search past a file that cannot
/// answer. Read from the binary its own activation file names, since no
/// property on the bus reports the product version.
///
/// Anything unreadable answers `false`, which keeps the whole configuration
/// being carried over: correct on every version, where the single preference
/// is correct only on recent ones.
fn frontend_continues_search(data_dirs: &[PathBuf]) -> bool {
    let activation = "dbus-1/services/org.freedesktop.portal.Desktop.service";
    let found = data_file(data_dirs, activation).ok().flatten();
    let Some(text) = found else { return false };
    let Ok(exec) = preferences::field(&text, "D-BUS Service", "Exec") else {
        return false;
    };
    let Some(binary) = exec
        .value
        .as_deref()
        .and_then(|e| e.split_whitespace().next())
    else {
        return false;
    };
    if !Path::new(binary).is_absolute() {
        return false;
    }
    ask_version(Path::new(binary))
        .as_deref()
        .and_then(parse_version)
        .is_some_and(|version| version >= SEARCH_CONTINUES_FROM)
}

fn xdg_dirs(variable: &str, default: &str) -> Vec<PathBuf> {
    std::env::split_paths(
        &std::env::var_os(variable)
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| default.into()),
    )
    .filter(|p| p.is_absolute())
    .collect()
}

impl Environment {
    fn current() -> Result<Self> {
        // A custom frontend search directory cannot be inferred from the app's
        // environment. Leave such installations to their configuration manager.
        if std::env::var_os("XDG_DESKTOP_PORTAL_DIR").is_some() {
            return Err(Error::Unsupported);
        }
        let config_home = dirs::config_dir()
            .filter(|p| p.is_absolute())
            .ok_or(Error::Unsupported)?;
        let data_home = dirs::data_dir()
            .filter(|p| p.is_absolute())
            .ok_or(Error::Unsupported)?;
        let mut data_dirs = vec![data_home];
        data_dirs.extend(xdg_dirs("XDG_DATA_DIRS", "/usr/local/share:/usr/share"));
        if !data_dirs.contains(&PathBuf::from("/usr/share")) {
            data_dirs.push("/usr/share".into());
        }
        let mut search_dirs = vec![config_home.clone()];
        search_dirs.extend(xdg_dirs("XDG_CONFIG_DIRS", "/etc/xdg"));
        search_dirs.push("/etc".into());
        search_dirs.extend(data_dirs.clone());
        let desktops = std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .split(':')
            .filter(|v| !v.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();
        let journal = config_home.join("favnyr/portal-activation.toml");
        let continues_search = frontend_continues_search(&data_dirs);
        Ok(Self {
            preferences: Preferences {
                config_home,
                search_dirs,
                desktops,
                journal,
                continues_search,
            },
            data_dirs,
        })
    }

    fn installed_file(&self, relative: &str) -> Result<Option<String>> {
        data_file(&self.data_dirs, relative)
    }

    fn installed(&self) -> Result<bool> {
        let Some(portal) = self.installed_file("xdg-desktop-portal/portals/favnyr.portal")? else {
            return Ok(false);
        };
        let Some(service) = self
            .installed_file("dbus-1/services/org.freedesktop.impl.portal.desktop.favnyr.service")?
        else {
            return Ok(false);
        };
        let name = super::service::BUS_NAME;
        if preferences::field(&portal, "portal", "DBusName")?
            .value
            .as_deref()
            != Some(name)
            || preferences::field(&service, "D-BUS Service", "Name")?
                .value
                .as_deref()
                != Some(name)
            || preferences::field(&portal, "portal", "Interfaces")?
                .value
                .as_deref()
                != Some("org.freedesktop.impl.portal.FileChooser;")
        {
            return Ok(false);
        }
        let Some(exec) = preferences::field(&service, "D-BUS Service", "Exec")?.value else {
            return Ok(false);
        };
        let Some(binary) = exec.strip_suffix(" --portal-filechooser") else {
            return Ok(false);
        };
        // Packaged /usr and Nix paths need no command-line quoting. Portable
        // registration will supply its own validated activation declaration.
        if binary.chars().any(char::is_whitespace) || !Path::new(binary).is_absolute() {
            return Ok(false);
        }
        Ok(std::fs::metadata(binary)
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
    }

    fn snapshot(&self) -> Result<Snapshot> {
        match self.preferences.state()? {
            State::Enabled => Ok(Snapshot {
                enabled: true,
                changeable: true,
                status: PortalSetupStatus::Enabled,
            }),
            State::External => Ok(Snapshot {
                enabled: true,
                changeable: false,
                status: PortalSetupStatus::External,
            }),
            State::Available => {
                let installed = self.installed()?;
                Ok(Snapshot {
                    enabled: false,
                    changeable: installed,
                    status: if installed {
                        PortalSetupStatus::Available
                    } else {
                        PortalSetupStatus::Missing
                    },
                })
            }
        }
    }
}

struct Snapshot {
    enabled: bool,
    changeable: bool,
    status: PortalSetupStatus,
}

fn failed(error: Error) -> PortalSetupStatus {
    match error {
        Error::Conflict => PortalSetupStatus::External,
        Error::Unsupported => PortalSetupStatus::Unsupported,
        Error::Io(error) => {
            tracing::warn!(%error, "Cannot update file chooser portal preferences");
            PortalSetupStatus::Failed
        }
    }
}

fn run(change: Option<bool>) -> Snapshot {
    let result = (|| -> Result<Snapshot> {
        let environment = Environment::current()?;
        if let Some(enabled) = change {
            if enabled && !environment.installed()? {
                return Ok(Snapshot {
                    enabled: false,
                    changeable: false,
                    status: PortalSetupStatus::Missing,
                });
            }
            if let Err(error) = environment.preferences.change(enabled) {
                let mut snapshot = environment.snapshot().unwrap_or(Snapshot {
                    enabled: !enabled,
                    changeable: false,
                    status: PortalSetupStatus::Failed,
                });
                snapshot.status = failed(error);
                snapshot.changeable = false;
                return Ok(snapshot);
            }
        }
        environment.snapshot()
    })();
    result.unwrap_or_else(|error| Snapshot {
        enabled: false,
        changeable: false,
        status: failed(error),
    })
}

fn start(window: &MainWindow, change: Option<bool>) {
    if window.get_portal_busy() {
        return;
    }
    if let Some(enabled) = change {
        window.set_portal_enabled(!enabled);
    }
    window.set_portal_busy(true);
    let weak = window.as_weak();
    if let Err(error) = std::thread::Builder::new()
        .name("portal-preferences".into())
        .spawn(move || {
            let snapshot = run(change);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak.upgrade() {
                    window.set_portal_enabled(snapshot.enabled);
                    window.set_portal_changeable(snapshot.changeable);
                    window.set_portal_status(snapshot.status);
                    window.set_portal_busy(false);
                }
            });
        })
    {
        tracing::warn!(%error, "Cannot start portal preferences worker");
        window.set_portal_status(PortalSetupStatus::Failed);
        window.set_portal_busy(false);
    }
}

pub(crate) fn attach(window: &MainWindow) {
    if crate::actions::in_flatpak() {
        return;
    }
    window.set_portal_supported(true);
    let weak = window.as_weak();
    window.on_portal_refresh(move || {
        if let Some(window) = weak.upgrade() {
            start(&window, None);
        }
    });
    let weak = window.as_weak();
    window.on_portal_change(move |enabled| {
        if let Some(window) = weak.upgrade() {
            start(&window, Some(enabled));
        }
    });
}

#[cfg(test)]
mod version_tests {
    use super::{SEARCH_CONTINUES_FROM, parse_version};

    #[test]
    fn a_version_answer_is_read_from_its_first_line_and_compared_in_order() {
        assert_eq!(parse_version("program01 1.22.1\n"), Some((1, 22, 1)));
        assert_eq!(parse_version("program01 1.21.1"), Some((1, 21, 1)));
        // Build suffixes and missing parts still place the version.
        assert_eq!(parse_version("program01 1.18"), Some((1, 18, 0)));
        assert_eq!(parse_version("program01 1.21.1-rc2"), Some((1, 21, 1)));
        assert_eq!(parse_version("1.20.0\nextra line"), Some((1, 20, 0)));
        for answer in ["", "program01", "program01 unknown"] {
            assert_eq!(parse_version(answer), None, "{answer}");
        }
        // The threshold is the release that carries the search onward.
        assert!(parse_version("p 1.21.1").unwrap() >= SEARCH_CONTINUES_FROM);
        assert!(parse_version("p 1.22.1").unwrap() >= SEARCH_CONTINUES_FROM);
        assert!(parse_version("p 2.0.0").unwrap() >= SEARCH_CONTINUES_FROM);
        assert!(parse_version("p 1.21.0").unwrap() < SEARCH_CONTINUES_FROM);
        assert!(parse_version("p 1.18.1").unwrap() < SEARCH_CONTINUES_FROM);
    }
}
