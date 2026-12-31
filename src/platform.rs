//! Cross-platform OS path, executable discovery, and subprocess helpers
//! for Linux, macOS, and Windows.
use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
};

#[cfg(windows)]
pub(crate) fn windows_file_info(
    path: &Path,
) -> std::io::Result<windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;

    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .open(path)?;
    windows_handle_info(&file)
}

#[cfg(windows)]
pub(crate) fn windows_handle_info(
    file: &std::fs::File,
) -> std::io::Result<windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns a live handle and info is writable for the entire call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(info)
}

/// Identify a regular file independently of its name, including hard links.
pub(crate) fn file_identity_key(path: &Path, metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        Some((metadata.dev(), metadata.ino()))
    }
    #[cfg(windows)]
    {
        let _ = metadata;
        let info = windows_file_info(path).ok()?;
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        (index != 0).then_some((u64::from(info.dwVolumeSerialNumber), index))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, metadata);
        None
    }
}

pub fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(profile) = env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(profile));
        }
        if let (Some(drive), Some(path)) = (env::var_os("HOMEDRIVE"), env::var_os("HOMEPATH")) {
            let mut full = OsString::from(drive);
            full.push(path);
            if !full.is_empty() {
                return Some(PathBuf::from(full));
            }
        }
        env::var_os("HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        env::var_os("HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
    }
}

/// OS-standard persistent data directory for packaged desktop apps.
pub fn default_desktop_data_dir() -> PathBuf {
    if let Some(explicit) = env::var_os("CUTLINE_DATA").filter(|v| !v.is_empty()) {
        return PathBuf::from(explicit);
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = home_dir() {
            return home.join("Library").join("Application Support").join("Cutline");
        }
    }
    #[cfg(windows)]
    {
        if let Some(local) = env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(local).join("Cutline");
        }
        if let Some(home) = home_dir() {
            return home.join("AppData").join("Local").join("Cutline");
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg).join("cutline");
        }
        if let Some(home) = home_dir() {
            return home.join(".local").join("share").join("cutline");
        }
    }
    PathBuf::from("data")
}

/// OS-standard downloads directory (used as fallback target for desktop exports).
pub fn downloads_dir() -> Option<PathBuf> {
    home_dir().map(|home| home.join("Downloads"))
}

/// Extra directories where CLI tools (Homebrew, npm global, Pi, FilmCraft) commonly live
/// even when GUI apps are launched without a shell login PATH.
pub fn extra_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(target_os = "macos")]
    {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
        dirs.push(PathBuf::from("/Applications/FilmCraft.app/Contents/MacOS"));
        if let Some(home) = home_dir() {
            dirs.push(home.join(".pi/agent/bin"));
            dirs.push(home.join(".local/bin"));
            dirs.push(home.join(".npm-global/bin"));
            dirs.push(home.join("Applications/FilmCraft.app/Contents/MacOS"));
        }
    }
    #[cfg(windows)]
    {
        if let Some(home) = home_dir() {
            dirs.push(home.join(".pi").join("agent").join("bin"));
            dirs.push(home.join("scoop").join("shims"));
            dirs.push(home.join(".local").join("bin"));
        }
        if let Some(appdata) = env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            dirs.push(PathBuf::from(appdata).join("npm"));
        }
        if let Some(local) = env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            dirs.push(PathBuf::from(&local).join("Programs").join("FilmCraft"));
            dirs.push(PathBuf::from(&local).join("Microsoft").join("WinGet").join("Links"));
        }
        if let Some(pf) = env::var_os("ProgramFiles").filter(|v| !v.is_empty()) {
            dirs.push(PathBuf::from(pf).join("FilmCraft"));
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(home) = home_dir() {
            dirs.push(home.join(".pi/agent/bin"));
            dirs.push(home.join(".local/bin"));
            dirs.push(home.join(".local/opt/Cutline"));
            dirs.push(home.join(".local/share/flatpak/app/ai.storyteller.filmcraft/current/active/files/bin"));
        }
        dirs.push(PathBuf::from("/var/lib/flatpak/app/ai.storyteller.filmcraft/current/active/files/bin"));
    }
    dirs
}

/// Find an executable by checking:
/// 1) explicit env var (if set & non-empty),
/// 2) current `PATH`,
/// 3) OS-specific common tool directories (`extra_bin_dirs`).
pub fn find_executable(env_var: &str, names: &[&str]) -> Option<PathBuf> {
    if let Some(explicit) = env::var_os(env_var).filter(|v| !v.is_empty()) {
        let path = PathBuf::from(&explicit);
        if path.is_file() || path.components().count() == 1 {
            return Some(path);
        }
        return Some(path);
    }
    let path_var = env::var_os("PATH").unwrap_or_default();
    for dir in env::split_paths(&path_var).chain(extra_bin_dirs()) {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Build an augmented PATH containing existing `extra_bin_dirs` so spawned Pi shells
/// can locate Homebrew/npm/user tools when launched from a packaged macOS/Windows GUI app.
pub fn augmented_path() -> Option<OsString> {
    let existing = env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = env::split_paths(&existing).collect();
    for extra in extra_bin_dirs() {
        if extra.is_dir() && !dirs.iter().any(|d| d == &extra) {
            dirs.push(extra);
        }
    }
    env::join_paths(dirs).ok()
}

/// Keep the AppImage runtime for WebKit, but let host tools load their own
/// libraries. AppRun also sets PYTHONHOME even when it bundles no Python.
#[cfg(target_os = "linux")]
fn configure_appimage_child(command: &mut std::process::Command) {
    let Some(appdir) = env::var_os("APPDIR").map(PathBuf::from) else {
        return;
    };
    if !appdir.is_absolute()
        || appdir.parent().is_none()
        || Path::new(command.get_program()).starts_with(&appdir)
    {
        return;
    }
    // Only adjust search paths injected by AppRun and its GTK/GStreamer
    // hooks. In particular, leave Pi's explicitly constructed PATH intact.
    for key in [
        "LD_LIBRARY_PATH",
        "PYTHONHOME",
        "PYTHONPATH",
        "PERLLIB",
        "XDG_DATA_DIRS",
        "QT_PLUGIN_PATH",
        "GSETTINGS_SCHEMA_DIR",
        "GI_TYPELIB_PATH",
        "GIO_MODULE_DIR",
        "GTK_DATA_PREFIX",
        "GTK_EXE_PREFIX",
        "GTK_PATH",
        "GTK_IM_MODULE_FILE",
        "GDK_PIXBUF_MODULE_FILE",
        "GST_PLUGIN_SYSTEM_PATH",
        "GST_PLUGIN_SYSTEM_PATH_1_0",
        "GST_PLUGIN_PATH_1_0",
        "GST_PLUGIN_SCANNER_1_0",
        "GST_PTP_HELPER_1_0",
    ] {
        if let Some(value) = env::var_os(key) {
            filter_appimage_paths(command, &appdir, key, &value);
        }
    }
}

#[cfg(target_os = "linux")]
fn filter_appimage_paths(
    command: &mut std::process::Command,
    appdir: &Path,
    key: &str,
    value: &std::ffi::OsStr,
) {
    if !env::split_paths(value).any(|path| path.starts_with(appdir)) {
        return;
    }
    // AppRun appends ':' for an absent host variable. An empty library
    // search entry would make the loader look in the working directory.
    let host = env::split_paths(value)
        .filter(|path| !path.as_os_str().is_empty() && !path.starts_with(appdir));
    if let Ok(paths) = env::join_paths(host) {
        if paths.is_empty() {
            command.env_remove(key);
        } else {
            command.env(key, paths);
        }
    }
}

pub(crate) fn host_command(program: &str) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    command.env_remove("OPENAI_API_KEY");
    #[cfg(target_os = "linux")]
    configure_appimage_child(&mut command);
    command
}

/// Isolate host tools from AppImage libraries and hide Windows console windows.
pub fn configure_background_command(command: &mut tokio::process::Command) {
    #[cfg(target_os = "linux")]
    configure_appimage_child(command.as_std_mut());
    #[cfg(windows)]
    {
        command.creation_flags(0x0800_0000);
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = command;
    }
}

/// Normalize a path string to forward slashes for FFmpeg muxer patterns (e.g. `image2`).
pub fn ffmpeg_pattern_dir(path: &Path) -> Option<String> {
    path.to_str().map(|s| s.replace('\\', "/").replace('%', "%%"))
}

/// Open a URL in the user's default system browser (cross-platform).
pub fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(windows)]
    let _ = std::process::Command::new("cmd").args(["/C", "start", "", url]).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = host_command("xdg-open").arg(url).spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn appimage_child_uses_host_libraries_without_changing_other_paths() {
        use std::ffi::OsStr;

        let mut command = std::process::Command::new("ffprobe");
        let appdir = Path::new("/tmp/Cutline App");
        let mut filter = |key: &str, value: &str| {
            filter_appimage_paths(&mut command, appdir, key, OsStr::new(value))
        };
        filter(
            "LD_LIBRARY_PATH",
            "/tmp/Cutline App/usr/lib/:/opt/lib:/tmp/Cutline App-dev/lib",
        );
        filter("PYTHONHOME", "/tmp/Cutline App/usr/");
        filter(
            "GST_PLUGIN_SYSTEM_PATH_1_0",
            "/tmp/Cutline App//usr/lib/gstreamer-1.0:",
        );
        filter("PYTHONPATH", "/home/user/python");

        let changes: std::collections::HashMap<_, _> = command.get_envs().collect();
        assert_eq!(
            changes[OsStr::new("LD_LIBRARY_PATH")],
            Some(OsStr::new("/opt/lib:/tmp/Cutline App-dev/lib"))
        );
        assert_eq!(changes[OsStr::new("PYTHONHOME")], None);
        assert_eq!(changes[OsStr::new("GST_PLUGIN_SYSTEM_PATH_1_0")], None);
        assert!(!changes.contains_key(OsStr::new("PYTHONPATH")));
    }

    #[test]
    fn ffmpeg_pattern_normalizes_backslashes_and_percent() {
        let p = Path::new(r"C:\Users\100%test\frames");
        assert_eq!(ffmpeg_pattern_dir(p).as_deref(), Some("C:/Users/100%%test/frames"));
    }
}
