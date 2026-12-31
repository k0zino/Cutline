use std::{
    fs,
    path::{Path, PathBuf},
};

/// Fail if an export launches an external tool and leave evidence on disk.
pub fn logging_tool(dir: &Path, name: &str, log: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let wrapper = dir.join(format!("{name}-logger.cmd"));
        let body = format!(
            "@echo off\r\n>>\"{}\" echo {name}\r\nexit /b 42\r\n",
            log.display()
        );
        fs::write(&wrapper, body).unwrap();
        wrapper
    }
    #[cfg(not(windows))]
    {
        let wrapper = dir.join(format!("{name}-logger.sh"));
        let body = format!(
            "#!/bin/sh\nprintf '%s %s\\n' '{name}' \"$*\" >> '{}'\nexit 42\n",
            log.display()
        );
        fs::write(&wrapper, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        }
        wrapper
    }
}
