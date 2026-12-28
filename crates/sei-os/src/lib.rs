//! What Sei needs of an operating system, where each has its own way. Nothing here knows Sei.
pub mod fs;
#[cfg(feature = "net")]
pub mod net;
#[cfg(feature = "signal")]
pub mod signal;

/// Who runs this process, as this system tells users apart for good: a number.
#[cfg(unix)]
pub fn user() -> std::io::Result<String> {
    Ok(nix::unistd::geteuid().to_string())
}

/// Who runs this process, as Windows tells users apart for good: the whole security identifier. A
/// part of it alone is somebody else on another computer.
#[cfg(windows)]
pub fn user() -> std::io::Result<String> {
    Ok(windows_permissions::utilities::current_process_sid()?.to_string())
}

/// What this computer calls itself.
pub fn name() -> Option<String> {
    #[cfg(unix)]
    return nix::unistd::gethostname().ok()?.into_string().ok();
    #[cfg(windows)]
    return std::env::var("COMPUTERNAME").ok();
}

/// What kind of computer this is, in the words of `uname`.
pub struct Kind {
    pub system: String,
    pub release: Option<String>,
    pub machine: String,
}

pub fn kind() -> std::io::Result<Kind> {
    #[cfg(unix)]
    {
        let about = nix::sys::utsname::uname()?;
        let text = |part: &std::ffi::OsStr| part.to_string_lossy().into_owned();
        Ok(Kind {
            system: text(about.sysname()),
            release: Some(text(about.release())),
            machine: text(about.machine()),
        })
    }
    #[cfg(windows)]
    Ok(Kind {
        system: "Windows".into(),
        release: None,
        machine: std::env::consts::ARCH.into(),
    })
}
