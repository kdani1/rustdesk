// Fork: what a Windows forwarded-microphone route switched, kept on disk.
//
// The route makes VB-CABLE's "CABLE Output" the default recording device for the three
// capture roles and puts the earlier devices back when forwarding stops. If the process dies
// first (crash, power loss), only this record knows what to put back: the server restores it
// at startup. The record stays open until every role is back, so a failed restore is retried
// at the next startup. A closed record is never used to decide anything: a role that is on the
// cable after a clean restore may have been put there by the user on purpose.
// The cable itself is never recorded as a previous device.
//
// Pure logic and file I/O only, so it is tested on every platform.
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

pub const ROLES: usize = 3;
pub const FILE_NAME: &str = "microphone_route.txt";
const VERSION: &str = "microphone-route v1";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RouteRecord {
    /// True from just before the defaults are switched until they have been restored.
    pub open: bool,
    /// Endpoint ID of the VB-CABLE recording endpoint the roles were switched to.
    pub target: String,
    /// Per role (console, multimedia, communications): the endpoint to go back to.
    pub previous: [Option<String>; ROLES],
}

impl RouteRecord {
    pub fn to_text(&self) -> String {
        let mut text = format!(
            "{VERSION}\nopen={}\ntarget={}\n",
            if self.open { 1 } else { 0 },
            self.target
        );
        for (role, previous) in self.previous.iter().enumerate() {
            text.push_str(&format!("role{role}={}\n", previous.as_deref().unwrap_or("")));
        }
        text
    }

    /// None for anything that is not a complete record of this version.
    pub fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines().map(|line| line.trim_end_matches('\r'));
        if lines.next()? != VERSION {
            return None;
        }
        let mut record = Self::default();
        let (mut open, mut target, mut roles) = (false, false, [false; ROLES]);
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let (key, value) = line.split_once('=')?;
            match key {
                "open" => {
                    record.open = match value {
                        "1" => true,
                        "0" => false,
                        _ => return None,
                    };
                    open = true;
                }
                "target" => {
                    record.target = value.to_owned();
                    target = true;
                }
                _ => {
                    let role: usize = key.strip_prefix("role")?.parse().ok()?;
                    if role >= ROLES {
                        return None;
                    }
                    record.previous[role] = (!value.is_empty()).then(|| value.to_owned());
                    roles[role] = true;
                }
            }
        }
        (open && target && !record.target.is_empty() && roles.iter().all(|r| *r)).then_some(record)
    }

    /// The previous endpoint of a role that an interrupted route left to restore, if the record
    /// is still open and was written for this same cable.
    pub fn remembered(&self, target: &str, role: usize) -> Option<&str> {
        if !self.open || self.target != target {
            return None;
        }
        self.previous
            .get(role)?
            .as_deref()
            .filter(|previous| *previous != target)
    }
}

/// The endpoint a role goes back to when forwarding stops: the current default unless that is
/// already the cable, else the one an interrupted route left to restore for that role, else
/// the real device another role uses now (a role left on the cable after the user fixed only
/// the default device in the Sound panel). Never the cable.
pub fn previous_for(
    current: &str,
    target: &str,
    remembered: Option<&str>,
    other_role: Option<&str>,
) -> Option<String> {
    if current != target {
        return Some(current.to_owned());
    }
    remembered
        .or(other_role)
        .filter(|previous| *previous != target)
        .map(str::to_owned)
}

/// The first current default that is a real device, for `previous_for`'s last fallback.
pub fn real_default<'a>(current: &'a [String], target: &str) -> Option<&'a str> {
    current.iter().map(String::as_str).find(|id| *id != target)
}

/// Roles to switch back after a crash: the default is still the cable, and a real previous
/// endpoint is known. A role the user has moved elsewhere in the meantime is left alone.
pub fn roles_to_recover(
    record: &RouteRecord,
    current: &[Option<String>; ROLES],
) -> Vec<(usize, String)> {
    if !record.open {
        return Vec::new();
    }
    (0..ROLES)
        .filter_map(|role| {
            let previous = record.remembered(&record.target, role)?;
            (current[role].as_deref() == Some(record.target.as_str()))
                .then(|| (role, previous.to_owned()))
        })
        .collect()
}

pub fn path_in(dir: &Path) -> PathBuf {
    dir.join(FILE_NAME)
}

/// A missing, unreadable or malformed file reads as no record.
pub fn load(path: &Path) -> Option<RouteRecord> {
    RouteRecord::parse(&fs::read_to_string(path).ok()?)
}

/// Writes the record so that a crash during the write leaves either the old or the new file.
pub fn save(path: &Path, record: &RouteRecord) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let temporary = path.with_extension("tmp");
    {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(record.to_text().as_bytes())?;
        file.sync_all()?;
    }
    fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CABLE: &str = "{0.0.1.00000000}.{acb5f3c7-cable}";
    const MIC: &str = "{0.0.1.00000000}.{11111111-mic}";
    const HEADSET: &str = "{0.0.1.00000000}.{22222222-headset}";

    fn record(open: bool, previous: [Option<&str>; ROLES]) -> RouteRecord {
        RouteRecord {
            open,
            target: CABLE.to_owned(),
            previous: previous.map(|p| p.map(str::to_owned)),
        }
    }

    #[test]
    fn microphone_route_record_round_trips_and_rejects_partial_files() {
        let original = record(true, [Some(MIC), None, Some(HEADSET)]);
        assert_eq!(RouteRecord::parse(&original.to_text()), Some(original.clone()));
        let crlf = original.to_text().replace('\n', "\r\n");
        assert_eq!(RouteRecord::parse(&crlf), Some(original.clone()));
        let text = original.to_text();
        let truncated = &text[..text.rfind("role2").unwrap()];
        assert_eq!(RouteRecord::parse(truncated), None, "a cut-off write is no record");
        assert_eq!(RouteRecord::parse(""), None);
        assert_eq!(RouteRecord::parse("microphone-route v2\nopen=1\n"), None);
        assert_eq!(RouteRecord::parse(&text.replace("open=1", "open=yes")), None);
        assert_eq!(RouteRecord::parse(&text.replace("role2=", "role3=")), None);
        assert_eq!(RouteRecord::parse(&text.replace(&format!("target={CABLE}"), "target=")), None);
    }

    #[test]
    fn microphone_route_never_takes_the_cable_as_previous() {
        assert_eq!(previous_for(MIC, CABLE, None, None).as_deref(), Some(MIC));
        assert_eq!(previous_for(MIC, CABLE, Some(HEADSET), Some(HEADSET)).as_deref(), Some(MIC), "the live default wins");
        assert_eq!(previous_for(CABLE, CABLE, Some(HEADSET), Some(MIC)).as_deref(), Some(HEADSET), "stuck role uses the interrupted route's device");
        assert_eq!(previous_for(CABLE, CABLE, None, Some(MIC)).as_deref(), Some(MIC), "else another role's real device");
        assert_eq!(previous_for(CABLE, CABLE, None, None), None, "stuck and nothing known: leave it");
        assert_eq!(previous_for(CABLE, CABLE, Some(CABLE), Some(CABLE)), None);
        let defaults = [CABLE.to_owned(), MIC.to_owned(), HEADSET.to_owned()];
        assert_eq!(real_default(&defaults, CABLE), Some(MIC));
        assert_eq!(real_default(&[CABLE.to_owned(), CABLE.to_owned()], CABLE), None);
        let interrupted = record(true, [Some(CABLE), Some(MIC), None]);
        assert_eq!(interrupted.remembered(CABLE, 0), None, "a recorded cable is ignored");
        assert_eq!(interrupted.remembered(CABLE, 1), Some(MIC));
        assert_eq!(interrupted.remembered("{other-cable}", 1), None, "only for the same cable");
        assert_eq!(interrupted.remembered(CABLE, 7), None);
        let clean = record(false, [Some(MIC), Some(MIC), Some(MIC)]);
        assert_eq!(clean.remembered(CABLE, 1), None, "a cleanly closed route decides nothing: the user may have chosen the cable since");
    }

    #[test]
    fn microphone_route_recovers_only_open_records_and_roles_still_on_the_cable() {
        let current = [Some(CABLE.to_owned()), Some(HEADSET.to_owned()), Some(CABLE.to_owned())];
        let open = record(true, [Some(MIC), Some(MIC), None]);
        assert_eq!(
            roles_to_recover(&open, &current),
            vec![(0, MIC.to_owned())],
            "role 1 was moved by the user, role 2 has nothing to go back to"
        );
        assert!(roles_to_recover(&record(false, [Some(MIC), Some(MIC), Some(MIC)]), &current).is_empty());
        assert!(roles_to_recover(&record(true, [Some(CABLE), None, None]), &current).is_empty());
        assert!(roles_to_recover(&open, &[None, None, None]).is_empty());
    }

    #[test]
    fn microphone_route_record_file_survives_rewrites_and_bad_content() {
        let dir = std::env::temp_dir().join(format!("rustdesk-mic-route-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = path_in(&dir);
        assert_eq!(load(&path), None);
        let first = record(true, [Some(MIC), Some(MIC), Some(HEADSET)]);
        save(&path, &first).unwrap();
        assert_eq!(load(&path), Some(first.clone()));
        let closed = RouteRecord { open: false, ..first };
        save(&path, &closed).unwrap();
        assert_eq!(load(&path), Some(closed));
        assert!(!path.with_extension("tmp").exists());
        fs::write(&path, "garbage").unwrap();
        assert_eq!(load(&path), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
