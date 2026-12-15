//! The parts of a problem report that describe the PC, so a reporter isn't asked again: how Arke
//! is installed and where (the path masked), its memory, the security software, and the drives.
//!
//! - Read only while the report is prepared (the card opened, an option changed, Refresh), on the
//!   report's background thread; never in the background or on a timer. The platform layer reads
//!   (`platform::sys::report_security`, `report_drives`); this module only words it.
//! - Masking follows the report's: the exe's folder names are always `***` but for well-known
//!   ones (`arke_core::scrub::mask_name`), with its root as a variable (`%ProgramFiles%`,
//!   `%LOCALAPPDATA%`) or only its drive; volume labels are `***` while "Hide file and folder
//!   names" is on. Product and driver names stay: they name software, not the user. The whole
//!   report is scrubbed afterwards as before.
//! - The lines are English like the rest of the report body; only the headings are translated.

use std::fmt::Write as _;

use arke_core::format::format_size_base;
use arke_core::scrub;

use crate::platform::types::{DriveKind, DriveReport, ProductState, SecurityReport};
use crate::update::PackageManager;

/// The kind of folder the running exe is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExePlace {
    /// Program Files (64-bit, or the 32-bit one).
    ProgramFiles,
    /// `%LOCALAPPDATA%`, where a per-user install, winget and the like put programs.
    LocalAppData,
    /// Anywhere else.
    Other,
}

impl ExePlace {
    /// How the report names it.
    const fn name(self) -> &'static str {
        match self {
            Self::ProgramFiles => "Program Files",
            Self::LocalAppData => "LocalAppData",
            Self::Other => "other",
        }
    }
}

/// The roots that make an [`ExePlace`], the variable each is shown as, and where it is on this PC
/// (`None` when the variable isn't set).
fn exe_roots() -> Vec<(ExePlace, &'static str, Option<String>)> {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    vec![
        (
            ExePlace::ProgramFiles,
            "%ProgramFiles%",
            var("ProgramW6432"),
        ),
        (
            ExePlace::ProgramFiles,
            "%ProgramFiles%",
            var("ProgramFiles"),
        ),
        (
            ExePlace::ProgramFiles,
            "%ProgramFiles(x86)%",
            var("ProgramFiles(x86)"),
        ),
        (
            ExePlace::LocalAppData,
            "%LOCALAPPDATA%",
            var("LOCALAPPDATA"),
        ),
    ]
}

/// The names of `rest` (`\Programs\Arke\arke.exe`), each masked by [`scrub::mask_name`].
fn mask_names(rest: &str) -> String {
    rest.split('\\')
        .map(scrub::mask_name)
        .collect::<Vec<_>>()
        .join("\\")
}

/// Where `exe` is, and its path as the report shows it: the root as its variable (or only the
/// drive, or `\\<server>`), every name below masked. Text only, so it works on any system.
pub(super) fn exe_place(
    exe: &str,
    roots: &[(ExePlace, &'static str, Option<String>)],
) -> (ExePlace, String) {
    let path = exe.replace('/', "\\");
    let path = if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned()
    };
    for (place, token, root) in roots {
        let Some(root) = root.as_deref() else {
            continue;
        };
        let root = root.replace('/', "\\");
        let root = root.trim_end_matches('\\');
        if root.len() < 3 {
            continue;
        }
        if path
            .get(..root.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(root))
            && let Some(rest) = path.get(root.len()..)
            && rest.starts_with('\\')
        {
            return (*place, format!("{token}{}", mask_names(rest)));
        }
    }
    let (root, rest) = if path.as_bytes().get(1) == Some(&b':') {
        (
            path.get(..2).unwrap_or_default().to_ascii_uppercase(),
            path.get(2..).unwrap_or_default(),
        )
    } else if let Some(unc) = path.strip_prefix(r"\\") {
        // The server is hidden; the share and below are masked like any name.
        (
            format!(r"\\{}", scrub::SERVER),
            unc.find('\\')
                .and_then(|at| unc.get(at..))
                .unwrap_or_default(),
        )
    } else {
        (String::new(), path.as_str())
    };
    (ExePlace::Other, format!("{root}{}", mask_names(rest)))
}

/// How this copy was installed, from what owns the exe: a package manager, the installer (for
/// all users when it put Arke in Program Files), or nobody (a plain exe); and whether it keeps
/// its files next to it (portable).
pub(super) fn install_method(
    manager: Option<PackageManager>,
    setup: bool,
    portable: bool,
    place: ExePlace,
) -> String {
    let method = match manager {
        Some(manager) => manager.name(),
        None if setup && place == ExePlace::ProgramFiles => "installer, all users",
        None if setup => "installer, this user",
        None if portable => return "portable".to_owned(),
        None => "plain exe",
    };
    if portable {
        format!("{method}, portable")
    } else {
        method.to_owned()
    }
}

/// The install line of the Environment section.
fn install_line() -> String {
    let exe = std::env::current_exe()
        .map_or_else(|_| String::new(), |exe| exe.to_string_lossy().into_owned());
    let (place, path) = exe_place(&exe, &exe_roots());
    format!(
        "- Install: {} ({}: {path})\n",
        install_method(
            crate::update::package_manager(),
            crate::update::installed_by_setup(),
            crate::platform::paths::portable_dir().is_some(),
            place,
        ),
        place.name()
    )
}

/// The memory line of the Environment section, from (peak working set, working set, peak
/// commit, commit) in bytes.
pub(super) fn memory_line(memory: Option<(u64, u64, u64, u64)>) -> String {
    let size = |bytes| format_size_base(bytes, false);
    memory.map_or_else(
        || "- Memory: unknown\n".to_owned(),
        |(peak_working_set, working_set, peak_commit, commit)| {
            format!(
                "- Memory: working set {} (peak {}), commit {} (peak {})\n",
                size(working_set),
                size(peak_working_set),
                size(commit),
                size(peak_commit)
            )
        },
    )
}

/// Install and memory lines for the Environment section. Background thread.
pub(super) fn environment_lines() -> String {
    format!(
        "{}{}",
        install_line(),
        memory_line(crate::platform::sys::memory_use())
    )
}

/// How the report words a product's state.
const fn state_name(state: ProductState) -> &'static str {
    match state {
        ProductState::On => "on",
        ProductState::Off => "off",
        ProductState::Snoozed => "snoozed",
        ProductState::Expired => "expired",
        ProductState::Unknown => "state unknown",
    }
}

/// The Security software section's lines.
pub(super) fn security_lines(report: &SecurityReport) -> String {
    let antivirus = match &report.antivirus {
        None => "not reported (no security center)".to_owned(),
        Some(products) if products.is_empty() => "none".to_owned(),
        Some(products) => products
            .iter()
            .map(|p| format!("{} ({})", p.name, state_name(p.state)))
            .collect::<Vec<_>>()
            .join(", "),
    };
    let filters = if report.filters.is_empty() {
        "none".to_owned()
    } else {
        report
            .filters
            .iter()
            .map(|f| {
                if f.disabled {
                    format!("{} (disabled)", f.name)
                } else {
                    f.name.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!("- Antivirus: {antivirus}\n- Antivirus file system filters: {filters}\n")
}

/// The Security software section. Background thread.
pub(super) fn security_section() -> String {
    security_lines(&crate::platform::sys::report_security())
}

/// How the report names a kind of drive.
const fn kind_name(kind: DriveKind) -> &'static str {
    match kind {
        DriveKind::Fixed => "fixed",
        DriveKind::Removable => "removable",
        DriveKind::Network => "network",
        DriveKind::Optical => "disc drive",
        DriveKind::VirtualDisk => "virtual disk (VHD)",
        DriveKind::RamDisk => "RAM disk",
        DriveKind::Unknown => "unknown",
    }
}

/// One drive's line. With `mask_names`, a label is `***`.
pub(super) fn drive_line(drive: &DriveReport, mask_names: bool) -> String {
    let mut line = format!("- {}: {}", drive.letter, kind_name(drive.kind));
    if let Some(provider) = &drive.provider {
        let _ = write!(line, " ({provider})");
    }
    if drive.locked {
        line.push_str(", BitLocker locked");
    }
    if let Some(file_system) = &drive.file_system {
        let _ = write!(line, ", {file_system}");
    }
    if drive.dev_drive {
        line.push_str(", Dev Drive");
    }
    if !drive.label.trim().is_empty() {
        if mask_names {
            let _ = write!(line, ", label {}", scrub::HIDDEN);
        } else {
            let _ = write!(line, ", label \"{}\"", drive.label.trim());
        }
    }
    if let Some((total, free)) = drive.space {
        let _ = write!(
            line,
            ", {} ({} free)",
            format_size_base(total, false),
            format_size_base(free, false)
        );
    }
    line.push('\n');
    line
}

/// The Disks section: a line per drive letter. Background thread.
pub(super) fn disks_section(mask_names: bool) -> String {
    let drives = crate::platform::sys::report_drives();
    if drives.is_empty() {
        return "- none\n".to_owned();
    }
    drives.iter().map(|d| drive_line(d, mask_names)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::types::{FilterDriver, SecurityProduct};

    fn roots() -> Vec<(ExePlace, &'static str, Option<String>)> {
        vec![
            (
                ExePlace::ProgramFiles,
                "%ProgramFiles%",
                Some(r"C:\Program Files".into()),
            ),
            (
                ExePlace::ProgramFiles,
                "%ProgramFiles(x86)%",
                Some(r"C:\Program Files (x86)\".into()),
            ),
            (ExePlace::LocalAppData, "%LOCALAPPDATA%", None),
            (
                ExePlace::LocalAppData,
                "%LOCALAPPDATA%",
                Some(r"C:\Users\alice\AppData\Local".into()),
            ),
        ]
    }

    /// The root becomes its variable, and names below it are hidden unless well known.
    #[test]
    fn the_exe_path_shows_its_place_and_hides_names() {
        assert_eq!(
            exe_place(r"C:\Program Files\Arke\arke.exe", &roots()),
            (
                ExePlace::ProgramFiles,
                r"%ProgramFiles%\Arke\arke.exe".to_owned()
            )
        );
        assert_eq!(
            exe_place(r"c:\program files (x86)\My Tools\arke.exe", &roots()),
            (
                ExePlace::ProgramFiles,
                r"%ProgramFiles(x86)%\***\arke.exe".to_owned()
            )
        );
        assert_eq!(
            exe_place(
                r"C:\Users\alice\AppData\Local\Programs\Arke\arke.exe",
                &roots()
            ),
            (
                ExePlace::LocalAppData,
                r"%LOCALAPPDATA%\Programs\Arke\arke.exe".to_owned()
            )
        );
        // A verbatim prefix and forward slashes change nothing.
        assert_eq!(
            exe_place(
                r"\\?\C:/Users/alice/AppData/Local/Programs/Arke/arke.exe",
                &roots()
            )
            .0,
            ExePlace::LocalAppData
        );
    }

    /// Elsewhere only the drive stays; a server is hidden.
    #[test]
    fn an_exe_elsewhere_keeps_only_its_drive() {
        assert_eq!(
            exe_place(r"d:\Tools\alice\arke-0.13.0.exe", &roots()),
            (ExePlace::Other, r"D:\***\***\***.exe".to_owned())
        );
        assert_eq!(
            exe_place(r"C:\Users\alice\scoop\apps\arke\current\arke.exe", &roots()),
            (
                ExePlace::Other,
                r"C:\Users\***\scoop\apps\arke\current\arke.exe".to_owned()
            )
        );
        assert_eq!(
            exe_place(r"\\nas\tools\arke.exe", &roots()),
            (ExePlace::Other, r"\\<server>\***\arke.exe".to_owned())
        );
        assert_eq!(
            exe_place(r"\\?\UNC\nas\tools\arke.exe", &roots()).1,
            r"\\<server>\***\arke.exe"
        );
        // A root that merely starts the same isn't the root.
        assert_eq!(
            exe_place(r"C:\Program Files2\arke.exe", &roots()),
            (ExePlace::Other, r"C:\***\arke.exe".to_owned())
        );
    }

    #[test]
    fn the_install_method_follows_what_owns_the_exe() {
        use ExePlace::{LocalAppData, Other, ProgramFiles};
        assert_eq!(
            install_method(None, true, false, ProgramFiles),
            "installer, all users"
        );
        assert_eq!(
            install_method(None, true, false, LocalAppData),
            "installer, this user"
        );
        assert_eq!(install_method(None, false, true, Other), "portable");
        assert_eq!(install_method(None, false, false, Other), "plain exe");
        assert_eq!(
            install_method(Some(PackageManager::Scoop), false, false, Other),
            "Scoop"
        );
        assert_eq!(
            install_method(Some(PackageManager::Winget), false, true, LocalAppData),
            "winget, portable"
        );
    }

    #[test]
    fn memory_is_in_binary_units() {
        let mb = 1024 * 1024;
        assert_eq!(
            memory_line(Some((240 * mb, 182 * mb, 200 * mb, 150 * mb))),
            "- Memory: working set 182 MB (peak 240 MB), commit 150 MB (peak 200 MB)\n"
        );
        assert_eq!(memory_line(None), "- Memory: unknown\n");
    }

    #[test]
    fn security_lists_products_and_filters() {
        let report = SecurityReport {
            antivirus: Some(vec![
                SecurityProduct {
                    name: "Example Antivirus".into(),
                    state: ProductState::On,
                },
                SecurityProduct {
                    name: "Other Shield".into(),
                    state: ProductState::Snoozed,
                },
            ]),
            filters: vec![
                FilterDriver {
                    name: "ExampleFilter".into(),
                    disabled: false,
                },
                FilterDriver {
                    name: "OldFilter".into(),
                    disabled: true,
                },
            ],
        };
        assert_eq!(
            security_lines(&report),
            "- Antivirus: Example Antivirus (on), Other Shield (snoozed)\n\
             - Antivirus file system filters: ExampleFilter, OldFilter (disabled)\n"
        );
        assert_eq!(
            security_lines(&SecurityReport::default()),
            "- Antivirus: not reported (no security center)\n\
             - Antivirus file system filters: none\n"
        );
        let none = SecurityReport {
            antivirus: Some(Vec::new()),
            filters: Vec::new(),
        };
        assert!(security_lines(&none).starts_with("- Antivirus: none\n"));
    }

    fn disk(letter: char, kind: DriveKind) -> DriveReport {
        DriveReport {
            letter,
            kind,
            file_system: None,
            label: String::new(),
            dev_drive: false,
            locked: false,
            space: None,
            provider: None,
        }
    }

    /// Labels are hidden while names are; everything else is spelled out.
    #[test]
    fn drive_lines_hide_labels_with_names() {
        let gb = 1024 * 1024 * 1024;
        let dev = DriveReport {
            file_system: Some("ReFS".into()),
            label: "Alice's projects".into(),
            dev_drive: true,
            space: Some((100 * gb, 80 * gb)),
            ..disk('D', DriveKind::Fixed)
        };
        assert_eq!(
            drive_line(&dev, true),
            "- D: fixed, ReFS, Dev Drive, label ***, 100 GB (80 GB free)\n"
        );
        assert_eq!(
            drive_line(&dev, false),
            "- D: fixed, ReFS, Dev Drive, label \"Alice's projects\", 100 GB (80 GB free)\n"
        );
        let locked = DriveReport {
            locked: true,
            ..disk('E', DriveKind::Removable)
        };
        assert_eq!(
            drive_line(&locked, true),
            "- E: removable, BitLocker locked\n"
        );
        let share = DriveReport {
            provider: Some("Microsoft Windows Network".into()),
            ..disk('Z', DriveKind::Network)
        };
        assert_eq!(
            drive_line(&share, true),
            "- Z: network (Microsoft Windows Network)\n"
        );
        let vhd = DriveReport {
            file_system: Some("NTFS".into()),
            ..disk('V', DriveKind::VirtualDisk)
        };
        assert_eq!(drive_line(&vhd, true), "- V: virtual disk (VHD), NTFS\n");
        assert_eq!(
            drive_line(&disk('G', DriveKind::Optical), true),
            "- G: disc drive\n"
        );
    }
}
