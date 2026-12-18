//! Fork-only: self-healing in-place update on Windows (the Install button of the fork feed).
//!
//! `update_me` of a fork build started as the verified `update.exe` (`fork_feed::install_offered`
//! -> `update_to_verified` -> `update.exe --update`) calls [`arm`] just before it stops the
//! service and copies itself over the install folder. [`arm`] mirrors the install folder into
//! `<guard dir>\backup`, writes `update-pending` (the new build number) and a watchdog script, and
//! registers it as a one-shot SYSTEM scheduled task, started when `update_me` returns.
//!
//! The new build's server process calls [`on_registered`] on its first rendezvous register
//! response; while `update-pending` names its own build it writes `update-ok-<build>`. Without that
//! marker within [`WAIT_SECS`], and unless the service runs with a `--server` process up for
//! [`ALIVE_SECS`] (rendezvous server unreachable), the watchdog stops the service, restores the backup, starts the
//! service again and leaves `update-rolled-back.txt` for [`rollback_note`]. It always deletes
//! its task and `update-pending`, and logs every step to `update-guard.log`.
//!
//! The guard dir is `<install dir's parent>\<app>-update-guard` (`C:\Program Files\RustDesk-update-guard`):
//! the watchdog runs as SYSTEM and copies the backup into the install folder, so the backup must
//! not be writable by users. Subfolders of `%ProgramData%` are (`Users` may create files there).

use std::path::{Path, PathBuf};

pub const WAIT_SECS: u32 = 180;
/// Without a rendezvous reply (server unreachable), a `--server` process of the install folder that
/// stayed up this long while the service runs keeps the new build: only a dead or crash-looping
/// build is rolled back.
const ALIVE_SECS: u32 = 60;
const PENDING_FILE: &str = "update-pending";
const MARKER_PREFIX: &str = "update-ok-";
const NOTE_FILE: &str = "update-rolled-back.txt";
const LOG_FILE: &str = "update-guard.log";
const SCRIPT_FILE: &str = "update-watchdog.ps1";
const BACKUP_DIR: &str = "backup";
const TASK_XML_FILE: &str = "update-watchdog-task.xml";
/// File name `update_to_verified` gives the elevated updater (verified_update.rs VERIFIED_EXE_FILENAME).
const VERIFIED_UPDATER_EXE: &str = "update.exe";

pub fn guard_dir(install_dir: &Path, app_name: &str) -> Option<PathBuf> {
    let parent = install_dir.parent().filter(|p| !p.as_os_str().is_empty())?;
    Some(parent.join(format!("{app_name}-update-guard")))
}

pub fn marker_name(build: u32) -> String {
    format!("{MARKER_PREFIX}{build}")
}

pub fn task_name(app_name: &str) -> String {
    let name: String = app_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    format!("{name}ForkUpdateGuard")
}

/// Only a fork build with the feed built in, started as the verified updater, while the service
/// runs (`update_me` starts it again only then, and the proof comes from the service).
pub fn should_arm(
    feed_enabled: bool,
    build: u32,
    updater_exe_name: &str,
    service_running: bool,
) -> bool {
    feed_enabled
        && build > 0
        && service_running
        && updater_exe_name.eq_ignore_ascii_case(VERIFIED_UPDATER_EXE)
}

/// What [`on_registered`] does with the content of `update-pending`.
pub fn should_confirm(pending: &str, own_build: u32) -> bool {
    own_build > 0 && pending.trim().parse::<u32>().ok() == Some(own_build)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// An on-demand SYSTEM task that also starts and keeps running on battery.
pub fn task_xml(command: &str, args: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Principals>
    <Principal id="Author">
      <UserId>S-1-5-18</UserId>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <ExecutionTimeLimit>PT1H</ExecutionTimeLimit>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{}</Command>
      <Arguments>{}</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        xml_escape(command),
        xml_escape(args)
    )
}

fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

pub fn watchdog_script(
    dir: &Path,
    install_dir: &Path,
    service: &str,
    exe_stem: &str,
    task: &str,
    build: u32,
) -> String {
    let dir = dir.to_string_lossy();
    format!(
        r#"$ErrorActionPreference = 'Continue'
$Dir = {dir}
$Inst = {inst}
$Svc = {svc}
$Proc = {proc}
$Task = {task}
$Bak = Join-Path $Dir {bak}
$Ok = Join-Path $Dir {ok}
$Pending = Join-Path $Dir {pending}
$Note = Join-Path $Dir {note}
$Log = Join-Path $Dir {log}
function Log($m) {{ "$(Get-Date -Format s) watchdog: $m" | Add-Content -Path $Log -Encoding utf8 }}
function ServerUpSecs {{
    $now = Get-Date
    $p = Get-CimInstance Win32_Process -Filter ("Name='" + $Proc.Replace("'", "\'") + ".exe'") -ErrorAction SilentlyContinue |
        Where-Object {{ $_.CommandLine -like '*--server*' -and $_.ExecutablePath -and $_.ExecutablePath.StartsWith($Inst + '\', [StringComparison]::OrdinalIgnoreCase) }} |
        Sort-Object CreationDate | Select-Object -First 1
    if ($p) {{ [int]($now - $p.CreationDate).TotalSeconds }} else {{ -1 }}
}}
try {{
    Log "start, waiting up to {wait} s for $Ok"
    $t = 0
    while ($t -lt {wait} -and !(Test-Path $Ok)) {{ Start-Sleep 5; $t += 5 }}
    $up = ServerUpSecs
    $svcState = (Get-Service $Svc -ErrorAction SilentlyContinue).Status
    if (Test-Path $Ok) {{
        Log "confirmed after ${{t}} s, keeping b{build}"
    }} elseif ("$svcState" -eq 'Running' -and $up -ge {alive}) {{
        Log "kept b{build}, rendezvous unreachable: service running, server process up $up s"
    }} elseif (!(Test-Path (Join-Path $Bak "$Proc.exe"))) {{
        Log "no confirmation, but no backup to restore"
    }} else {{
        Log "no confirmation within {wait} s (service $svcState, server up $up s), rolling back"
        Stop-Service $Svc -Force -ErrorAction SilentlyContinue
        Start-Sleep 3
        Get-Process $Proc -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
        Start-Sleep 2
        robocopy $Bak $Inst /MIR /R:3 /W:2 /NP /NFL /NDL | Out-Null
        Log "restore robocopy rc=$LASTEXITCODE"
        try {{ Start-Service $Svc -ErrorAction Stop }} catch {{ Log "Start-Service failed: $_" }}
        Log "service after rollback: $((Get-Service $Svc).Status)"
        "rolled-back b{build} $(Get-Date -Format s)" | Set-Content -Path $Note -Encoding ascii
    }}
}} catch {{
    Log "error: $_"
}} finally {{
    Remove-Item $Pending -ErrorAction SilentlyContinue
    schtasks.exe /Delete /TN $Task /F 2>&1 | Out-Null
    Log "task removed (rc=$LASTEXITCODE)"
}}
"#,
        dir = ps_quote(&dir),
        inst = ps_quote(&install_dir.to_string_lossy()),
        svc = ps_quote(service),
        proc = ps_quote(exe_stem),
        task = ps_quote(task),
        bak = ps_quote(BACKUP_DIR),
        ok = ps_quote(&marker_name(build)),
        pending = ps_quote(PENDING_FILE),
        note = ps_quote(NOTE_FILE),
        log = ps_quote(LOG_FILE),
        wait = WAIT_SECS,
        alive = ALIVE_SECS,
    )
}

#[cfg(windows)]
fn log_line(dir: &Path, msg: &str) {
    use std::io::Write;
    hbb_common::log::info!("fork update guard: {msg}");
    let line = format!(
        "{} {msg}\r\n",
        chrono::Local::now().format("%Y-%m-%dT%H:%M:%S")
    );
    let res = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(LOG_FILE))
        .and_then(|mut f| f.write_all(line.as_bytes()));
    if let Err(e) = res {
        hbb_common::log::warn!("fork update guard: cannot write the log: {e}");
    }
}

#[cfg(windows)]
fn run_hidden(program: &str, args: &[&str]) -> std::io::Result<std::process::Output> {
    use std::os::windows::process::CommandExt;
    std::process::Command::new(program)
        .args(args)
        .creation_flags(winapi::um::winbase::CREATE_NO_WINDOW)
        .output()
}

/// Starts the watchdog task when dropped, i.e. after `update_me` ran its commands, whatever
/// their result.
#[cfg(windows)]
pub struct Armed {
    dir: PathBuf,
    task: String,
}

#[cfg(windows)]
impl Drop for Armed {
    fn drop(&mut self) {
        match run_hidden("schtasks.exe", &["/Run", "/TN", &self.task]) {
            Ok(o) if o.status.success() => log_line(&self.dir, "watchdog task started"),
            res => {
                log_line(
                    &self.dir,
                    &format!("cannot start the watchdog task: {res:?}"),
                );
                let _ = run_hidden("schtasks.exe", &["/Delete", "/TN", &self.task, "/F"]);
                let _ = std::fs::remove_file(self.dir.join(PENDING_FILE));
            }
        }
    }
}

/// Called by `update_me` right before its commands run. `None` (with the reason logged) leaves the
/// update as upstream does it.
#[cfg(windows)]
pub fn arm(install_dir: &str, service_running: bool) -> Option<Armed> {
    // `update.exe` is the portable packer: it runs the extracted rustdesk.exe and names itself in
    // this variable.
    let updater_name =
        std::env::var(crate::common::PORTABLE_APPNAME_RUNTIME_ENV_KEY).unwrap_or_default();
    let build = crate::fork_feed::fork_build();
    if !should_arm(
        crate::fork_feed::enabled(),
        build,
        &updater_name,
        service_running,
    ) {
        hbb_common::log::info!(
            "fork update guard: not armed (updater {updater_name:?}, b{build}, service running {service_running})"
        );
        return None;
    }
    let app_name = crate::get_app_name();
    let install_dir = Path::new(install_dir);
    let dir = guard_dir(install_dir, &app_name)?;
    if let Err(e) = std::fs::create_dir_all(&dir) {
        hbb_common::log::error!("fork update guard: cannot create {dir:?}: {e}");
        return None;
    }
    match prepare(&dir, install_dir, &app_name, build) {
        Ok(task) => Some(Armed { dir, task }),
        Err(e) => {
            log_line(
                &dir,
                &format!("not armed, the update runs without a watchdog: {e}"),
            );
            let _ = std::fs::remove_file(dir.join(PENDING_FILE));
            None
        }
    }
}

#[cfg(windows)]
fn prepare(
    dir: &Path,
    install_dir: &Path,
    app_name: &str,
    build: u32,
) -> hbb_common::ResultType<String> {
    use hbb_common::bail;
    log_line(
        dir,
        &format!("=== arming for b{build}, install folder {install_dir:?}"),
    );
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with(MARKER_PREFIX) || name == NOTE_FILE {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let task = task_name(app_name);
    let _ = run_hidden("schtasks.exe", &["/Delete", "/TN", &task, "/F"]);

    let bak = dir.join(BACKUP_DIR);
    let (src, dst) = (install_dir.to_string_lossy(), bak.to_string_lossy());
    let out = run_hidden(
        "robocopy.exe",
        &[&*src, &*dst, "/MIR", "/R:3", "/W:2", "/NP", "/NFL", "/NDL"],
    )?;
    let rc = out.status.code().unwrap_or(-1);
    log_line(dir, &format!("backup robocopy rc={rc}"));
    let exe_stem = app_name;
    if !(0..8).contains(&rc) || !bak.join(format!("{exe_stem}.exe")).exists() {
        bail!("backup failed (robocopy rc={rc})");
    }

    std::fs::write(dir.join(PENDING_FILE), build.to_string())?;
    let script = dir.join(SCRIPT_FILE);
    // With a BOM, Windows PowerShell 5.1 reads the script as UTF-8 (paths may not be ASCII).
    std::fs::write(
        &script,
        format!(
            "\u{feff}{}",
            watchdog_script(dir, install_dir, app_name, exe_stem, &task, build)
        ),
    )?;
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
    let command = format!("{system_root}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe");
    let args = format!(
        "-NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File \"{}\"",
        script.to_string_lossy()
    );
    // XML, because only there can the task run on battery and survive unplugging mid-restore.
    let xml_path = dir.join(TASK_XML_FILE);
    let mut xml = vec![0xFF, 0xFE];
    for u in task_xml(&command, &args).encode_utf16() {
        xml.extend_from_slice(&u.to_le_bytes());
    }
    std::fs::write(&xml_path, xml)?;
    let out = run_hidden(
        "schtasks.exe",
        &[
            "/Create",
            "/F",
            "/TN",
            &task,
            "/XML",
            &xml_path.to_string_lossy(),
        ],
    )?;
    if !out.status.success() {
        bail!(
            "schtasks /Create failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    log_line(dir, &format!("backup in {bak:?}, task {task} created"));
    Ok(task)
}

/// Rendezvous hook: the first register response of this process confirms a pending update of
/// this build. Later calls cost one atomic load.
#[cfg(windows)]
pub fn on_registered() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static CHECKED: AtomicBool = AtomicBool::new(false);
    if CHECKED.swap(true, Ordering::Relaxed) {
        return;
    }
    let Some(dir) = std::env::current_exe().ok().and_then(|exe| {
        exe.parent()
            .and_then(|d| guard_dir(d, &crate::get_app_name()))
    }) else {
        return;
    };
    let Ok(pending) = std::fs::read_to_string(dir.join(PENDING_FILE)) else {
        return;
    };
    let build = crate::fork_feed::fork_build();
    if !should_confirm(&pending, build) {
        return;
    }
    match std::fs::write(dir.join(marker_name(build)), b"ok") {
        Ok(()) => log_line(
            &dir,
            &format!("b{build} registered with the rendezvous server, marker written"),
        ),
        Err(e) => log_line(&dir, &format!("cannot write the marker: {e}")),
    }
}

/// For the UI: set when the watchdog restored the previous build. The caller decides when to
/// clear it ([`clear_rollback_note`]).
#[cfg(windows)]
pub fn rollback_note() -> Option<String> {
    let dir = std::env::current_exe().ok().and_then(|exe| {
        exe.parent()
            .and_then(|d| guard_dir(d, &crate::get_app_name()))
    })?;
    let text = std::fs::read_to_string(dir.join(NOTE_FILE)).ok()?;
    Some(format!("Az update visszaállítva ({})", text.trim()))
}

#[cfg(windows)]
pub fn clear_rollback_note() {
    if let Some(dir) = std::env::current_exe().ok().and_then(|exe| {
        exe.parent()
            .and_then(|d| guard_dir(d, &crate::get_app_name()))
    }) {
        let _ = std::fs::remove_file(dir.join(NOTE_FILE));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_dir_is_a_sibling_of_the_install_folder() {
        let pf = Path::new("C:\\Program Files");
        let dir = guard_dir(&pf.join("RustDesk"), "RustDesk");
        assert_eq!(dir, Some(pf.join("RustDesk-update-guard")));
        assert_eq!(guard_dir(Path::new("RustDesk"), "RustDesk"), None);
    }

    #[test]
    fn marker_and_confirmation_name_the_build() {
        assert_eq!(marker_name(46), "update-ok-46");
        assert!(should_confirm("46\r\n", 46));
        assert!(!should_confirm("45", 46));
        assert!(!should_confirm("", 0));
        assert!(!should_confirm("garbage", 46));
        assert_eq!(task_name("Rust Desk-1"), "RustDesk1ForkUpdateGuard");
    }

    #[test]
    fn arms_only_for_the_fork_feed_verified_updater_with_a_running_service() {
        assert!(should_arm(true, 46, "UPDATE.exe", true));
        assert!(!should_arm(false, 46, "update.exe", true));
        assert!(!should_arm(true, 0, "update.exe", true));
        assert!(!should_arm(true, 46, "rustdesk.exe", true));
        assert!(!should_arm(true, 46, "update.exe", false));
    }

    #[test]
    fn script_quotes_paths_and_names_the_marker() {
        let s = watchdog_script(
            Path::new("C:\\it's\\g"),
            Path::new("C:\\Program Files\\RustDesk"),
            "RustDesk",
            "RustDesk",
            "RustDeskForkUpdateGuard",
            46,
        );
        assert!(s.contains("$Dir = 'C:\\it''s\\g'"));
        assert!(s.contains("$Inst = 'C:\\Program Files\\RustDesk'"));
        assert!(s.contains("'update-ok-46'"));
        assert!(s.contains("schtasks.exe /Delete /TN $Task /F"));
        assert!(s.contains("$up -ge 60"));
    }

    #[test]
    fn task_runs_on_battery_with_escaped_arguments() {
        let x = task_xml("C:\\ps.exe", "-File \"C:\\a&b\\w.ps1\"");
        assert!(x.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(x.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(x.contains("<Arguments>-File &quot;C:\\a&amp;b\\w.ps1&quot;</Arguments>"));
    }
}
