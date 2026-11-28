//! File system actions: open, reveal, copy, trash, delete, uninstall.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};

use crate::model::NodeId;

/// Open a file or folder with the default application.
pub fn open_path(path: &Path) -> Result<(), String> {
    open::that_detached(path).map_err(|e| e.to_string())
}

/// Show the item selected in the system file manager.
pub fn reveal(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let arg = format!("/select,\"{}\"", path.display());
        Command::new(windows_dir().join("explorer.exe"))
            .raw_arg(arg)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let target = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        open::that_detached(target).map_err(|e| e.to_string())
    }
}

/// Normalised form of a path for comparisons: verbatim prefixes removed, on Windows also
/// lowercase with backslashes, and without a trailing separator.
pub(crate) fn normalized(path: &Path) -> String {
    let s = path.to_string_lossy();
    #[cfg(windows)]
    {
        let s = s.replace('/', "\\");
        let s = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            rest.to_owned()
        } else {
            s
        };
        s.trim_end_matches('\\').to_lowercase()
    }
    #[cfg(not(windows))]
    {
        let t = s.trim_end_matches('/');
        if t.is_empty() {
            "/".to_owned()
        } else {
            t.to_owned()
        }
    }
}

/// `path` equals `base` or lies inside it (both normalised).
pub(crate) fn is_at_or_below(path: &str, base: &str) -> bool {
    let sep = if cfg!(windows) { '\\' } else { '/' };
    path == base
        || path
            .strip_prefix(base)
            .is_some_and(|rest| rest.starts_with(sep))
}

/// Parent of a normalised path, or `None` at a root.
fn parent_of(path: &str) -> Option<&str> {
    let sep = if cfg!(windows) { '\\' } else { '/' };
    let i = path.rfind(sep)?;
    Some(&path[..i])
}

#[cfg(windows)]
fn env_norm(var: &str) -> Option<String> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(|v| normalized(Path::new(&v)))
}

/// Folders inside `%SystemRoot%` whose contents the cleanup suggestions may remove.
#[cfg(windows)]
const WINDOWS_CLEANABLE_DIRS: [&str; 5] = [
    "temp",
    r"softwaredistribution\download",
    "minidump",
    "livekernelreports",
    r"serviceprofiles\networkservice\appdata\local\microsoft\windows\deliveryoptimization\cache",
];

/// Reason given for system folders that may be emptied but not removed.
const CONTENTS_ONLY: &str = "system folder (only its contents can be cleaned)";

/// Why the contents of the folder `path` must not be removed, if they must not.
pub fn contents_protection_reason(path: &Path) -> Option<&'static str> {
    match protection_reason(path) {
        Some(CONTENTS_ONLY) => None,
        other => other,
    }
}

/// Paths that must never be deleted from this app.
pub fn protection_reason(path: &Path) -> Option<&'static str> {
    if path.components().count() <= 1 || path.parent().is_none() {
        return Some("drive / file system root");
    }
    let lower = normalized(path);
    // `C:` after the prefix was removed, or a share root such as `\\server\share`.
    if Path::new(&lower).parent().is_none() {
        return Some("drive / file system root");
    }
    #[cfg(windows)]
    {
        let sys_drive = env_norm("SystemDrive").unwrap_or_else(|| "c:".into());
        let sys_root = env_norm("SystemRoot").unwrap_or_else(|| format!("{sys_drive}\\windows"));
        let at_drive_root = parent_of(&lower).is_some_and(|p| !p.contains('\\'));
        let name = lower.rsplit('\\').next().unwrap_or_default();

        let critical_files = ["pagefile.sys", "hiberfil.sys", "swapfile.sys", "bootmgr"];
        if at_drive_root && critical_files.contains(&name) {
            return Some("system managed file (change it in Windows settings)");
        }
        // Inside the Windows folder only the locations the cleanup suggestions point at may
        // be removed; everything else there belongs to the operating system.
        if is_at_or_below(&lower, &sys_root) {
            if lower == format!("{sys_root}\\memory.dmp") {
                return None;
            }
            for dir in WINDOWS_CLEANABLE_DIRS {
                let base = format!("{sys_root}\\{dir}");
                if lower == base {
                    // The folder itself stays; its contents may be cleaned.
                    return Some(CONTENTS_ONLY);
                }
                if is_at_or_below(&lower, &base) {
                    return None;
                }
            }
            return Some("inside the Windows system directory");
        }
        let mut exact: Vec<String> = [
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramW6432",
            "ProgramData",
        ]
        .iter()
        .filter_map(|v| env_norm(v))
        .collect();
        exact.extend([
            format!("{sys_drive}\\program files"),
            format!("{sys_drive}\\program files (x86)"),
            format!("{sys_drive}\\programdata"),
            format!("{sys_drive}\\users"),
        ]);
        if let Some(profile) = env_norm("USERPROFILE")
            && let Some(users) = parent_of(&profile)
        {
            exact.push(users.to_owned());
        }
        if exact.contains(&lower) {
            return Some("essential system folder");
        }
        if env_norm("USERPROFILE").is_some_and(|p| p == lower) {
            return Some("your user profile folder");
        }
        // Folders at the root of a drive that Windows manages itself. The Recycle Bin is
        // emptied through Windows instead (see `empty_recycle_bin`).
        let managed = [
            "system volume information",
            "boot",
            "recovery",
            "efi",
            "$recycle.bin",
        ];
        if let Some((drive, rest)) = lower.split_once('\\')
            && Path::new(drive).parent().is_none()
            && managed
                .iter()
                .any(|m| rest == *m || rest.starts_with(&format!("{m}\\")))
        {
            return Some("folder managed by Windows");
        }
        for pf in ["ProgramFiles", "ProgramW6432"]
            .iter()
            .filter_map(|v| env_norm(v))
        {
            if is_at_or_below(&lower, &format!("{pf}\\windowsapps")) {
                return Some("Microsoft Store app files (uninstall the app instead)");
            }
        }
    }
    #[cfg(unix)]
    {
        let protected = [
            "/bin",
            "/sbin",
            "/usr",
            "/etc",
            "/lib",
            "/lib64",
            "/boot",
            "/home",
            "/var",
            "/opt",
            "/System",
            "/Users",
            "/Library",
            "/Applications",
        ];
        if protected.contains(&lower.as_str()) {
            return Some("essential system folder");
        }
        if ["/System", "/usr", "/bin", "/sbin", "/boot"]
            .iter()
            .any(|p| is_at_or_below(&lower, p))
        {
            return Some("inside a system directory");
        }
        if std::env::var_os("HOME").is_some_and(|h| normalized(Path::new(&h)) == lower) {
            return Some("your home folder");
        }
    }
    None
}

/// Personal folders that may be emptied but should not be deleted as a whole by accident
/// (for example through "Delete folder" on a program found in Downloads).
pub fn whole_delete_reason(path: &Path) -> Option<&'static str> {
    let lower = normalized(path);
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(|h| normalized(Path::new(&h)))?;
    let sep = if cfg!(windows) { "\\" } else { "/" };
    let names = [
        "desktop",
        "documents",
        "downloads",
        "pictures",
        "music",
        "videos",
        "onedrive",
        "appdata",
        "appdata\\local",
        "appdata\\roaming",
        "appdata\\locallow",
    ];
    let personal = names.iter().any(|n| {
        let n = n.replace('\\', sep);
        if cfg!(windows) {
            lower == format!("{home}{sep}{n}")
        } else {
            lower.to_lowercase() == format!("{home}{sep}{n}").to_lowercase()
        }
    });
    personal.then_some("personal folder (empty it instead of deleting it)")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteMode {
    RecycleBin,
    Permanent,
}

#[derive(Debug, Clone)]
pub struct DeleteTarget {
    pub id: NodeId,
    pub path: PathBuf,
    /// Delete only the folder contents, keep the folder itself.
    pub contents_only: bool,
    pub size: u64,
}

pub struct DeleteOutcome {
    pub target: DeleteTarget,
    pub result: Result<(), String>,
    /// For contents-only targets: the children that were removed (by name). Only these may
    /// be marked deleted, whatever `result` says.
    pub removed_children: Vec<String>,
}

/// A delete batch running on a background thread.
pub struct DeleteJob {
    pub total: usize,
    pub done: Arc<AtomicUsize>,
    pub mode: DeleteMode,
    rx: Receiver<Vec<DeleteOutcome>>,
}

impl DeleteJob {
    pub fn start(targets: Vec<DeleteTarget>, mode: DeleteMode, ctx: egui::Context) -> Self {
        let total = targets.len();
        let done = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();
        let d = done.clone();
        std::thread::spawn(move || {
            let mut outcomes = Vec::with_capacity(targets.len());
            for t in targets {
                let (result, removed) = if t.contents_only {
                    delete_contents(&t.path, mode)
                } else {
                    (delete_one(&t.path, mode), Vec::new())
                };
                outcomes.push(DeleteOutcome {
                    target: t,
                    result,
                    removed_children: removed,
                });
                d.fetch_add(1, Ordering::Relaxed);
                ctx.request_repaint();
            }
            let _ = tx.send(outcomes);
            ctx.request_repaint();
        });
        Self {
            total,
            done,
            mode,
            rx,
        }
    }

    pub fn progress(&self) -> usize {
        self.done.load(Ordering::Relaxed)
    }

    pub fn poll(&self) -> Option<Vec<DeleteOutcome>> {
        self.rx.try_recv().ok()
    }
}

fn delete_one(path: &Path, mode: DeleteMode) -> Result<(), String> {
    if let Some(reason) = protection_reason(path).or_else(|| whole_delete_reason(path)) {
        return Err(format!("protected: {reason}"));
    }
    match mode {
        DeleteMode::RecycleBin => trash::delete(path).map_err(|e| e.to_string()),
        DeleteMode::Permanent => {
            let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
            remove_entry(path, Some(meta.file_type()))
        }
    }
}

/// Remove a single entry without following links: a link to a folder removes only the link.
fn remove_entry(path: &Path, file_type: Option<std::fs::FileType>) -> Result<(), String> {
    match file_type {
        Some(t) if t.is_dir() => std::fs::remove_dir_all(path),
        // A directory symlink or junction is removed with `remove_dir` on Windows.
        Some(t) if t.is_symlink() => {
            std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path))
        }
        _ => std::fs::remove_file(path),
    }
    .map_err(|e| e.to_string())
}

/// Delete everything inside a folder. Returns the names of the children that were removed;
/// the result is an error if any child could not be removed (in use, protected, ...).
fn delete_contents(path: &Path, mode: DeleteMode) -> (Result<(), String>, Vec<String>) {
    if let Some(reason) = contents_protection_reason(path) {
        return (Err(format!("protected: {reason}")), Vec::new());
    }
    let entries = match std::fs::read_dir(path) {
        Ok(e) => e,
        Err(e) => return (Err(e.to_string()), Vec::new()),
    };
    let mut removed = Vec::new();
    let mut failed = 0usize;
    let mut last_err = None;
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                failed += 1;
                last_err = Some(e.to_string());
                continue;
            }
        };
        let p = entry.path();
        let r = match protection_reason(&p) {
            Some(reason) => Err(format!("protected: {reason}")),
            None => match mode {
                DeleteMode::RecycleBin => trash::delete(&p).map_err(|e| e.to_string()),
                DeleteMode::Permanent => remove_entry(&p, entry.file_type().ok()),
            },
        };
        match r {
            Ok(()) => removed.push(entry.file_name().to_string_lossy().into_owned()),
            Err(e) => {
                failed += 1;
                last_err = Some(e);
            }
        }
    }
    match last_err {
        Some(e) => (
            Err(format!(
                "{failed} item(s) could not be removed (in use?): {e}"
            )),
            removed,
        ),
        None => (Ok(()), removed),
    }
}

/// Empty the Recycle Bin of the drive that `root` is on, through Windows (which also asks
/// for confirmation). Returns true when the bin is empty afterwards; false when the user
/// cancelled or items were left.
pub fn empty_recycle_bin(root: &Path) -> Result<bool, String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::{
            SHEmptyRecycleBinW, SHQUERYRBINFO, SHQueryRecycleBinW,
        };
        let wide: Vec<u16> = root
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let items_left = || -> Result<i64, String> {
            let mut info = SHQUERYRBINFO {
                cbSize: size_of::<SHQUERYRBINFO>() as u32,
                i64Size: 0,
                i64NumItems: 0,
            };
            // SAFETY: `wide` is NUL-terminated and `info` is a valid, sized out parameter.
            let hr = unsafe { SHQueryRecycleBinW(wide.as_ptr(), &mut info) };
            if hr < 0 {
                return Err(format!(
                    "Could not read the Recycle Bin (error 0x{:08X}).",
                    hr as u32
                ));
            }
            Ok(info.i64NumItems)
        };
        if items_left()? == 0 {
            return Ok(true);
        }
        // SAFETY: `wide` is NUL-terminated; no owner window, Windows shows its own dialog.
        // The result is not trusted on its own: cancelling is detected by counting again.
        unsafe { SHEmptyRecycleBinW(std::ptr::null_mut(), wide.as_ptr(), 0) };
        Ok(items_left()? == 0)
    }
    #[cfg(not(windows))]
    {
        let _ = root;
        Err("Emptying the Recycle Bin is only supported on Windows".into())
    }
}

/// Run an uninstaller command line taken from the registry.
///
/// The uninstaller is started directly when its program can be found; only command lines
/// that cannot be split that way go through `cmd.exe`, always by its full path.
pub fn run_uninstaller(command_line: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const ERROR_ELEVATION_REQUIRED: i32 = 740;
        let via_cmd = || {
            Command::new(windows_dir().join(r"System32\cmd.exe"))
                .raw_arg(format!("/C \"{command_line}\""))
                .spawn()
        };
        let result = match split_command_line(command_line) {
            Some((program, args)) => match Command::new(program).raw_arg(args).spawn() {
                // cmd.exe shows the administrator prompt for uninstallers that need it.
                Err(e) if e.raw_os_error() == Some(ERROR_ELEVATION_REQUIRED) => via_cmd(),
                other => other,
            },
            None => via_cmd(),
        };
        result.map(|_| ()).map_err(|e| e.to_string())
    }
    #[cfg(not(windows))]
    {
        let _ = command_line;
        Err("Uninstalling is only supported on Windows".into())
    }
}

/// The Windows folder, from `%SystemRoot%`.
#[cfg(windows)]
fn windows_dir() -> PathBuf {
    std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
}

/// Replace `%NAME%` with the value of the environment variable (unknown names are kept).
#[cfg(windows)]
fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        let Some(len) = rest[start + 1..].find('%') else {
            break;
        };
        let name = &rest[start + 1..start + 1 + len];
        out.push_str(&rest[..start]);
        match std::env::var(name) {
            Ok(v) if !name.is_empty() => out.push_str(&v),
            _ => out.push_str(&rest[start..start + len + 2]),
        }
        rest = &rest[start + len + 2..];
    }
    out.push_str(rest);
    out
}

/// Split an uninstall command line into an existing program and its arguments:
/// `"C:\Program Files\App\unins000.exe" /SILENT`, `C:\App\uninst.exe /S` or
/// `MsiExec.exe /X{GUID}` (looked up in System32).
#[cfg(windows)]
fn split_command_line(command_line: &str) -> Option<(PathBuf, String)> {
    let line = command_line.trim();
    let (program, args) = if let Some(quoted) = line.strip_prefix('"') {
        let end = quoted.find('"')?;
        (&quoted[..end], &quoted[end + 1..])
    } else {
        // The first ".exe" that ends a word: paths without quotes may contain spaces.
        let lower = line.to_ascii_lowercase();
        let end = lower
            .match_indices(".exe")
            .map(|(i, _)| i + 4)
            .find(|&e| e == line.len() || line[e..].starts_with(' '))?;
        (&line[..end], &line[end..])
    };
    let program = PathBuf::from(expand_env(program.trim()));
    let program = if program.components().count() == 1 {
        windows_dir().join("System32").join(program)
    } else {
        program
    };
    (program.is_absolute() && program.is_file()).then(|| (program, args.trim().to_owned()))
}

/// Open the system "Apps & features" settings page.
pub fn open_apps_settings() -> Result<(), String> {
    #[cfg(windows)]
    {
        open::that_detached("ms-settings:appsfeatures").map_err(|e| e.to_string())
    }
    #[cfg(not(windows))]
    {
        Err("Not supported on this platform".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permanent_delete_and_empty_folder() {
        let dir = std::env::temp_dir().join(format!("storagescout_del_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("keep/inner")).unwrap();
        std::fs::write(dir.join("keep/a.txt"), b"a").unwrap();
        std::fs::write(dir.join("keep/inner/b.txt"), b"b").unwrap();
        std::fs::write(dir.join("gone.txt"), b"x").unwrap();

        assert!(delete_one(&dir.join("gone.txt"), DeleteMode::Permanent).is_ok());
        assert!(!dir.join("gone.txt").exists());

        let (r, removed) = delete_contents(&dir.join("keep"), DeleteMode::Permanent);
        assert!(r.is_ok());
        let mut removed = removed;
        removed.sort();
        assert_eq!(removed, vec!["a.txt".to_owned(), "inner".to_owned()]);
        assert!(dir.join("keep").exists());
        assert_eq!(std::fs::read_dir(dir.join("keep")).unwrap().count(), 0);
        // A folder that cannot be read reports that nothing was removed.
        let (r, removed) = delete_contents(&dir.join("missing"), DeleteMode::Permanent);
        assert!(r.is_err());
        assert!(removed.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Moves two temp files to the real Recycle Bin, so it is ignored by default.
    #[test]
    #[ignore]
    fn recycle_bin_batch_deletes_all() {
        let dir = std::env::temp_dir().join(format!("storagescout_trash_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("storagescout_test_a.mp4");
        let b = dir.join("storagescout_test_b.mp4");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let ra = delete_one(&a, DeleteMode::RecycleBin);
        let rb = delete_one(&b, DeleteMode::RecycleBin);
        assert!(ra.is_ok(), "{ra:?}");
        assert!(rb.is_ok(), "{rb:?}");
        assert!(!a.exists() && !b.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn splits_uninstall_command_lines() {
        let msiexec = windows_dir().join(r"System32\msiexec.exe");
        let msi = msiexec.to_string_lossy().to_lowercase();
        let split =
            |s: &str| split_command_line(s).map(|(p, a)| (p.to_string_lossy().to_lowercase(), a));
        assert_eq!(
            split("MsiExec.exe /X{1234}"),
            Some((msi.clone(), "/X{1234}".into()))
        );
        assert_eq!(
            split(&format!("\"{}\" /x {{1}}", msiexec.display())),
            Some((msi.clone(), "/x {1}".into()))
        );
        assert_eq!(
            split(r"%SystemRoot%\System32\msiexec.exe /I x"),
            Some((msi, "/I x".into()))
        );
        // Programs that cannot be found go through cmd.exe instead.
        assert_eq!(split(r"C:\Nope\uninstall.exe /S"), None);
        assert_eq!(split("rundll32 shell32.dll,Control_RunDLL"), None);
        assert_eq!(expand_env(r"%NO_SUCH_VAR_X%\a"), r"%NO_SUCH_VAR_X%\a");
    }

    #[test]
    fn protects_roots() {
        #[cfg(windows)]
        {
            assert!(protection_reason(Path::new("C:\\")).is_some());
            assert!(protection_reason(Path::new("C:\\Windows")).is_some());
            assert!(protection_reason(Path::new("C:\\Windows\\System32\\drivers")).is_some());
            assert!(protection_reason(Path::new("C:\\pagefile.sys")).is_some());
            assert!(protection_reason(Path::new("C:\\Users\\x\\Downloads\\a.zip")).is_none());

            let win = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
            let w = |rel: &str| PathBuf::from(format!("{win}\\{rel}"));
            // The whole Windows folder is protected, not only System32.
            assert!(protection_reason(&w("SysWOW64")).is_some());
            assert!(protection_reason(&w("Fonts\\arial.ttf")).is_some());
            // ... except what the cleanup suggestions point at.
            assert!(protection_reason(&w("Temp\\x.tmp")).is_none());
            assert!(protection_reason(&w("MEMORY.DMP")).is_none());
            assert!(protection_reason(&w("Temp")).is_some());
            assert!(contents_protection_reason(&w("Temp")).is_none());
            assert!(contents_protection_reason(&w("SoftwareDistribution\\Download")).is_none());
            assert!(contents_protection_reason(&w("SysWOW64")).is_some());
            // Verbatim paths are not a way around the rules.
            assert!(protection_reason(&PathBuf::from(format!("\\\\?\\{win}\\SysWOW64"))).is_some());
            assert!(protection_reason(Path::new("\\\\?\\C:\\")).is_some());
            assert!(protection_reason(Path::new("D:\\System Volume Information\\x")).is_some());
            assert!(protection_reason(Path::new("D:\\$Recycle.Bin")).is_some());
            assert!(protection_reason(Path::new("D:\\Games\\boot")).is_none());
            if let Ok(pf) = std::env::var("ProgramFiles") {
                assert!(protection_reason(Path::new(&pf)).is_some());
                assert!(protection_reason(&Path::new(&pf).join("WindowsApps\\x")).is_some());
                assert!(protection_reason(&Path::new(&pf).join("SomeApp")).is_none());
            }
            if let Ok(home) = std::env::var("USERPROFILE") {
                let downloads = Path::new(&home).join("Downloads");
                assert!(protection_reason(&downloads).is_none());
                assert!(whole_delete_reason(&downloads).is_some());
                assert!(whole_delete_reason(&downloads.join("setup.exe")).is_none());
            }
        }
        #[cfg(unix)]
        {
            assert!(protection_reason(Path::new("/")).is_some());
            assert!(protection_reason(Path::new("/usr")).is_some());
            assert!(protection_reason(Path::new("/usr/")).is_some());
            assert!(protection_reason(Path::new("/etc")).is_some());
            assert!(protection_reason(Path::new("/usr/lib/x.so")).is_some());
            assert!(protection_reason(Path::new("/tmp/a.zip")).is_none());
        }
    }
}
